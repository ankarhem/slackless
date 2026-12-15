//! Lightweight, zero-dependency, theme-aware syntax highlighter for fenced code blocks and
//! snippet cards. Emits exact byte-length [`TokenKind`] spans summing to the input's byte length
//! so GPUI [`gpui_kit::gpui::TextRun`]s preserve full text selection and copy fidelity.

use gpui_kit::gpui::Hsla;

/// Supported syntax-highlighting languages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Xml,
    Json,
    Rust,
    Js,
    Python,
    Shell,
    Sql,
    Diff,
    CSharp,
    Go,
    Cpp,
    Java,
    Kotlin,
    Swift,
    Ruby,
    Yaml,
    Toml,
    Css,
    Markdown,
    Docker,
    Hcl,
    Graphql,
    Log,
    Ini,
    Proto,
    Http,
    Makefile,
    Nix,
    PowerShell,
    Php,
    Lua,
    Elixir,
    Scala,
    Zig,
    Nginx,
    Plain,
}

/// Semantic token category mapped to a dark- or light-mode color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Keyword,
    String,
    Number,
    Comment,
    Tag,
    Attr,
    Type,
    DiffAdd,
    DiffDel,
    DiffHunk,
}

impl Lang {
    /// Detect the language from an optional fence/filetype hint, filename, and content sample.
    /// Generic hints like `"text"` or `"Plain Text"` fall through to filename and content
    /// auto-detection so XML plists like `Chalk_Custom.terminal` still highlight cleanly.
    pub fn detect(hint: Option<&str>, filename: Option<&str>, sample: &str) -> Self {
        if let Some(lang) = hint.and_then(Self::from_hint) {
            return lang;
        }
        if let Some(lang) = filename.and_then(Self::from_filename) {
            return lang;
        }
        Self::from_content(sample)
    }

    fn from_filename(filename: &str) -> Option<Self> {
        let base = filename
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(filename)
            .trim()
            .to_ascii_lowercase();
        if base == "dockerfile" || base.starts_with("dockerfile.") || base.ends_with(".dockerfile")
        {
            return Some(Self::Docker);
        }
        if matches!(base.as_str(), "gemfile" | "rakefile") {
            return Some(Self::Ruby);
        }
        if matches!(base.as_str(), "makefile" | "gnumakefile" | "justfile") {
            return Some(Self::Makefile);
        }
        if base == "nginx.conf" || base.ends_with(".nginx") {
            return Some(Self::Nginx);
        }
        if base == ".env"
            || base.starts_with(".env.")
            || base.ends_with(".env")
            || matches!(base.as_str(), ".editorconfig" | ".gitconfig")
        {
            return Some(Self::Ini);
        }
        base.rsplit_once('.')
            .and_then(|(_, ext)| Self::from_hint(ext))
    }

    fn from_hint(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "xml" | "html" | "htm" | "svg" | "plist" | "xhtml" | "terminal" => Some(Self::Xml),
            "json" | "jsonc" | "jsonl" => Some(Self::Json),
            "rust" | "rs" => Some(Self::Rust),
            "js" | "javascript" | "jsx" | "ts" | "typescript" | "tsx" | "mjs" | "cjs" => {
                Some(Self::Js)
            }
            "py" | "python" | "py3" => Some(Self::Python),
            "sh" | "bash" | "zsh" | "fish" | "shell" | "shellscript" | "console" => {
                Some(Self::Shell)
            }
            "sql" | "postgres" | "postgresql" | "mysql" | "sqlite" => Some(Self::Sql),
            "diff" | "patch" => Some(Self::Diff),
            "cs" | "csharp" | "c#" | "csx" => Some(Self::CSharp),
            "go" | "golang" => Some(Self::Go),
            "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hxx" | "hh" | "objc" | "mm" => {
                Some(Self::Cpp)
            }
            "java" => Some(Self::Java),
            "kt" | "kts" | "kotlin" => Some(Self::Kotlin),
            "swift" => Some(Self::Swift),
            "rb" | "ruby" | "rake" | "gemspec" => Some(Self::Ruby),
            "yaml" | "yml" => Some(Self::Yaml),
            "toml" => Some(Self::Toml),
            "css" | "scss" | "sass" | "less" => Some(Self::Css),
            "md" | "markdown" | "mdx" => Some(Self::Markdown),
            "dockerfile" | "docker" => Some(Self::Docker),
            "hcl" | "tf" | "tfvars" | "terraform" => Some(Self::Hcl),
            "graphql" | "gql" => Some(Self::Graphql),
            "log" | "logs" => Some(Self::Log),
            "ini" | "env" | "dotenv" | "properties" | "conf" | "cfg" | "editorconfig" => {
                Some(Self::Ini)
            }
            "proto" | "protobuf" => Some(Self::Proto),
            "http" | "rest" => Some(Self::Http),
            "makefile" | "make" | "mk" | "just" | "justfile" => Some(Self::Makefile),
            "nix" => Some(Self::Nix),
            "ps1" | "psm1" | "psd1" | "pwsh" | "powershell" => Some(Self::PowerShell),
            "php" | "phtml" => Some(Self::Php),
            "lua" => Some(Self::Lua),
            "ex" | "exs" | "elixir" => Some(Self::Elixir),
            "scala" | "sc" => Some(Self::Scala),
            "zig" => Some(Self::Zig),
            "nginx" => Some(Self::Nginx),
            _ => None,
        }
    }

    fn from_content(sample: &str) -> Self {
        let trimmed = sample.trim_start();
        if trimmed.is_empty() {
            return Self::Plain;
        }
        if trimmed.starts_with("<?php") {
            return Self::Php;
        }
        if trimmed.starts_with("<?xml")
            || trimmed.starts_with("<!DOCTYPE")
            || trimmed.starts_with("<!doctype")
            || trimmed.starts_with("<plist")
            || trimmed.starts_with("<html")
            || trimmed.starts_with("<svg")
        {
            return Self::Xml;
        }
        if trimmed.starts_with("diff --git ")
            || (trimmed.starts_with("--- ") && trimmed.contains("\n+++ "))
            || trimmed.starts_with("@@ ")
        {
            return Self::Diff;
        }
        if let Some(first_line) = trimmed.lines().next()
            && let Some(rest) = first_line.strip_prefix("#!")
        {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            let interp = match parts.as_slice() {
                [cmd, arg, ..] if cmd.ends_with("/env") || *cmd == "env" => *arg,
                [cmd, ..] => cmd.rsplit('/').next().unwrap_or(cmd),
                [] => "",
            };
            let interp = interp.to_ascii_lowercase();
            if interp.starts_with("python") {
                return Self::Python;
            }
            if interp.starts_with("ruby") {
                return Self::Ruby;
            }
            if interp.starts_with("lua") {
                return Self::Lua;
            }
            if interp.starts_with("php") {
                return Self::Php;
            }
            if matches!(interp.as_str(), "pwsh" | "powershell") {
                return Self::PowerShell;
            }
            if matches!(
                interp.as_str(),
                "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish"
            ) {
                return Self::Shell;
            }
            if matches!(interp.as_str(), "node" | "nodejs" | "deno" | "bun") {
                return Self::Js;
            }
        }
        if (trimmed.starts_with('{') || trimmed.starts_with('[')) && trimmed.contains("\":") {
            return Self::Json;
        }
        let first_lines: String = trimmed.lines().take(8).collect::<Vec<_>>().join("\n");
        if let Some(first_line) = first_lines.lines().next() {
            let fl = first_line.trim();
            if fl.starts_with("HTTP/1.")
                || fl.starts_with("HTTP/2")
                || (is_http_method_line(fl) && fl.contains(" HTTP/"))
            {
                return Self::Http;
            }
        }
        if first_lines.contains("#include <") || first_lines.contains("#include \"") {
            return Self::Cpp;
        }
        if first_lines.contains("syntax = \"proto")
            || (first_lines.contains("message ")
                && first_lines.contains("service ")
                && first_lines.contains("rpc "))
        {
            return Self::Proto;
        }
        if first_lines.contains("@import(\"") {
            return Self::Zig;
        }
        if first_lines.starts_with(".PHONY:") {
            return Self::Makefile;
        }
        if first_lines.contains("server {")
            && (first_lines.contains("listen ")
                || first_lines.contains("location ")
                || first_lines.contains("proxy_pass "))
        {
            return Self::Nginx;
        }
        if first_lines.contains("nixpkgs")
            && (first_lines.contains("let")
                || first_lines.contains("mkDerivation")
                || first_lines.contains("outputs ="))
        {
            return Self::Nix;
        }
        if let Some(first_code_line) = first_lines
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            && first_code_line
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("FROM "))
            && first_lines.lines().any(|l| {
                let t = l.trim_start();
                let word = t.split_whitespace().next().unwrap_or("");
                matches!(
                    word.to_ascii_uppercase().as_str(),
                    "RUN" | "COPY" | "WORKDIR" | "CMD" | "ENTRYPOINT" | "ENV" | "EXPOSE" | "ADD"
                )
            })
        {
            return Self::Docker;
        }
        if first_lines.contains("fn ")
            && (first_lines.contains("->")
                || first_lines.contains("let ")
                || first_lines.contains("pub "))
        {
            return Self::Rust;
        }
        if first_lines.contains("using System")
            || (first_lines.contains("namespace ")
                && (first_lines.contains("public class ")
                    || first_lines.contains("public record ")
                    || first_lines.contains("public interface ")))
        {
            return Self::CSharp;
        }
        if first_lines.contains("case class ")
            || (first_lines.contains("object ")
                && first_lines.contains("def ")
                && first_lines.contains("extends "))
        {
            return Self::Scala;
        }
        let pkg_line = first_lines
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("package "));
        if let Some(pkg) = pkg_line {
            if !pkg.ends_with(';')
                && (first_lines.contains("func ") || first_lines.contains("import "))
            {
                return Self::Go;
            }
            if pkg.ends_with(';') && first_lines.contains("import ") {
                return Self::Java;
            }
        }
        if first_lines.contains("public class ")
            || first_lines.contains("public interface ")
            || first_lines.contains("public static void main")
        {
            return Self::Java;
        }
        if first_lines.contains("fun ")
            && (first_lines.contains("val ")
                || first_lines.contains("var ")
                || first_lines.contains("data class "))
        {
            return Self::Kotlin;
        }
        if first_lines.contains("import Swift")
            || first_lines.contains("import Foundation")
            || first_lines.contains("import SwiftUI")
            || (first_lines.contains("func ") && first_lines.contains("guard let "))
        {
            return Self::Swift;
        }
        let upper = first_lines.to_ascii_uppercase();
        if (upper.starts_with("SELECT ") && upper.contains(" FROM "))
            || upper.starts_with("CREATE TABLE ")
            || upper.starts_with("INSERT INTO ")
            || upper.starts_with("ALTER TABLE ")
        {
            return Self::Sql;
        }
        if (trimmed.starts_with("query ")
            || trimmed.starts_with("mutation ")
            || trimmed.starts_with("subscription ")
            || trimmed.starts_with("type Query")
            || trimmed.starts_with("type Mutation"))
            && first_lines.contains('{')
        {
            return Self::Graphql;
        }
        if first_lines.contains("defmodule ") && first_lines.contains(" do") {
            return Self::Elixir;
        }
        if first_lines.contains("require_relative ")
            || (first_lines.contains("def ")
                && first_lines.lines().any(|l| l.trim() == "end")
                && !first_lines
                    .lines()
                    .any(|l| l.trim_start().starts_with("def ") && l.trim_end().ends_with(':')))
        {
            return Self::Ruby;
        }
        if first_lines.contains("def ") && first_lines.contains(':') {
            return Self::Python;
        }
        if (first_lines.contains("const ")
            || first_lines.contains("function ")
            || first_lines.contains("interface ")
            || first_lines.contains("export default ")
            || first_lines.contains("export const ")
            || first_lines.contains("export function "))
            && (first_lines.contains("=>")
                || first_lines.contains('{')
                || first_lines.contains(';'))
        {
            return Self::Js;
        }
        if first_lines.lines().next().is_some_and(|l| {
            let t = l.trim();
            t.starts_with('[') && t.ends_with(']') && t.len() >= 3
        }) && first_lines.contains(" = ")
        {
            return Self::Toml;
        }
        if first_lines.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("$ ")
                || l.starts_with("cargo ")
                || l.starts_with("git ")
                || l.starts_with("curl ")
                || l.starts_with("export ")
                || l.starts_with("docker ")
                || l.starts_with("npm ")
                || l.starts_with("kubectl ")
        }) {
            return Self::Shell;
        }
        if first_lines.lines().any(looks_like_log_line) {
            return Self::Log;
        }
        Self::Plain
    }
}

/// Map `kind` to a legible foreground color in dark or light mode.
pub fn token_color(kind: TokenKind, dark: bool, fg: Hsla) -> Hsla {
    crate::theme::syntax_token_color(kind, dark, fg)
}

/// Tokenize `code` for `lang`, returning merged `(byte_len, TokenKind)` spans whose lengths sum
/// exactly to `code.len()`.
pub fn highlight(lang: Lang, code: &str) -> Vec<(usize, TokenKind)> {
    if code.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    match lang {
        Lang::Plain => push(&mut out, code.len(), TokenKind::Plain),
        Lang::Diff => highlight_diff(code, &mut out),
        Lang::Xml => highlight_xml(code, &mut out),
        Lang::Json => highlight_json(code, &mut out),
        Lang::Yaml => highlight_yaml(code, &mut out),
        Lang::Toml => highlight_toml(code, &mut out),
        Lang::Css => highlight_css(code, &mut out),
        Lang::Markdown => highlight_markdown(code, &mut out),
        Lang::Docker => highlight_dockerfile(code, &mut out),
        Lang::Log => highlight_log(code, &mut out),
        Lang::Ini => highlight_ini(code, &mut out),
        Lang::Http => highlight_http(code, &mut out),
        Lang::Makefile => highlight_makefile(code, &mut out),
        Lang::Rust
        | Lang::Js
        | Lang::Python
        | Lang::Shell
        | Lang::Sql
        | Lang::CSharp
        | Lang::Go
        | Lang::Cpp
        | Lang::Java
        | Lang::Kotlin
        | Lang::Swift
        | Lang::Ruby
        | Lang::Hcl
        | Lang::Graphql
        | Lang::Proto
        | Lang::Nix
        | Lang::PowerShell
        | Lang::Php
        | Lang::Lua
        | Lang::Elixir
        | Lang::Scala
        | Lang::Zig
        | Lang::Nginx => {
            highlight_code(lang, code, &mut out);
        }
    }
    out
}

fn push(out: &mut Vec<(usize, TokenKind)>, len: usize, kind: TokenKind) {
    if len == 0 {
        return;
    }
    if let Some((last_len, last_kind)) = out.last_mut()
        && *last_kind == kind
    {
        *last_len += len;
        return;
    }
    out.push((len, kind));
}

fn highlight_diff(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    for line in code.split_inclusive('\n') {
        let kind =
            if line.starts_with("+++ ") || line.starts_with("--- ") || line.starts_with("diff ") {
                TokenKind::Keyword
            } else if line.starts_with("@@") {
                TokenKind::DiffHunk
            } else if line.starts_with('+') {
                TokenKind::DiffAdd
            } else if line.starts_with('-') {
                TokenKind::DiffDel
            } else {
                TokenKind::Plain
            };
        push(out, line.len(), kind);
    }
}

fn highlight_xml(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if code[i..].starts_with("<!--") {
            let end = code[i + 4..]
                .find("-->")
                .map(|off| i + 4 + off + 3)
                .unwrap_or(bytes.len());
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if bytes[i] == b'<' {
            let tag_start = i;
            let is_decl = code[i..].starts_with("<?") || code[i..].starts_with("<!");
            let is_close = code[i..].starts_with("</");
            let prefix_len = if is_decl || is_close { 2 } else { 1 };
            push(out, prefix_len, TokenKind::Plain);
            i += prefix_len;

            // Tag or declaration name.
            let name_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b'>' | b'/' | b'?')
            {
                i += next_char_len(code, i);
            }
            if i > name_start {
                push(
                    out,
                    i - name_start,
                    if is_decl {
                        TokenKind::Keyword
                    } else {
                        TokenKind::Tag
                    },
                );
            }

            // Inside tag: attributes, quoted values, closing bracket.
            while i < bytes.len() {
                if bytes[i] == b'>' {
                    push(out, 1, TokenKind::Plain);
                    i += 1;
                    break;
                }
                if (bytes[i] == b'/' || bytes[i] == b'?')
                    && i + 1 < bytes.len()
                    && bytes[i + 1] == b'>'
                {
                    push(out, 2, TokenKind::Plain);
                    i += 2;
                    break;
                }
                if bytes[i] == b'"' || bytes[i] == b'\'' {
                    let quote = bytes[i];
                    let start = i;
                    i += 1;
                    while i < bytes.len() && bytes[i] != quote {
                        i += next_char_len(code, i);
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    push(out, i - start, TokenKind::String);
                } else if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                    let start = i;
                    while i < bytes.len()
                        && (bytes[i].is_ascii_alphanumeric()
                            || matches!(bytes[i], b'_' | b'-' | b':'))
                    {
                        i += 1;
                    }
                    let word = &code[start..i];
                    let kind = if is_decl && matches!(word, "PUBLIC" | "SYSTEM") {
                        TokenKind::Keyword
                    } else {
                        TokenKind::Attr
                    };
                    push(out, i - start, kind);
                } else {
                    let step = next_char_len(code, i);
                    push(out, step, TokenKind::Plain);
                    i += step;
                }
            }
            debug_assert!(i > tag_start);
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += next_char_len(code, i);
            }
            push(out, i - start, TokenKind::Plain);
        }
    }
}

fn highlight_json(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if code[i..].starts_with("//") {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if code[i..].starts_with("/*") {
            let end = code[i + 2..]
                .find("*/")
                .map(|off| i + 2 + off + 2)
                .unwrap_or(bytes.len());
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        match bytes[i] {
            b'"' => {
                let start = i;
                i = scan_quoted(code, i, b'"');
                let mut look = i;
                while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                    look += 1;
                }
                let kind = if look < bytes.len() && bytes[look] == b':' {
                    TokenKind::Attr
                } else {
                    TokenKind::String
                };
                push(out, i - start, kind);
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() => {
                let start = i;
                i = scan_number(bytes, i + 1);
                push(out, i - start, TokenKind::Number);
            }
            b'0'..=b'9' => {
                let start = i;
                i = scan_number(bytes, i);
                push(out, i - start, TokenKind::Number);
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let kind = match &code[start..i] {
                    "true" | "false" | "null" => TokenKind::Keyword,
                    _ => TokenKind::Plain,
                };
                push(out, i - start, kind);
            }
            _ => {
                let step = next_char_len(code, i);
                push(out, step, TokenKind::Plain);
                i += step;
            }
        }
    }
}

fn highlight_yaml(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    for line in code.split_inclusive('\n') {
        let bytes = line.as_bytes();
        let mut i = 0;

        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        push(out, i, TokenKind::Plain);
        if i >= bytes.len() {
            continue;
        }

        if bytes[i] == b'#' {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            push(out, bytes.len() - end, TokenKind::Plain);
            continue;
        }

        let trimmed_eol = line[i..].trim_end_matches(['\r', '\n']);
        if trimmed_eol == "---" || trimmed_eol == "..." {
            push(out, trimmed_eol.len(), TokenKind::Keyword);
            push(out, bytes.len() - (i + trimmed_eol.len()), TokenKind::Plain);
            continue;
        }

        if bytes[i] == b'-'
            && (i + 1 >= bytes.len() || matches!(bytes[i + 1], b' ' | b'\t' | b'\r' | b'\n'))
        {
            push(out, 1, TokenKind::Keyword);
            i += 1;
            let ws_start = i;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            push(out, i - ws_start, TokenKind::Plain);
        }

        if i < bytes.len()
            && !matches!(bytes[i], b'"' | b'\'' | b'#' | b'[' | b'{')
            && let Some(colon) = find_yaml_key_colon(&line[i..])
        {
            push(out, colon, TokenKind::Attr);
            push(out, 1, TokenKind::Plain);
            i += colon + 1;
        }

        highlight_yaml_value(&line[i..], out);
    }
}

fn find_yaml_key_colon(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'\n' | b'\r' | b'#') {
            return None;
        }
        if b == b':'
            && i > 0
            && (i + 1 >= bytes.len() || matches!(bytes[i + 1], b' ' | b'\t' | b'\r' | b'\n'))
        {
            return Some(i);
        }
        i += next_char_len(s, i);
    }
    None
}

fn highlight_yaml_value(s: &str, out: &mut Vec<(usize, TokenKind)>) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t')) {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let start = i;
            i = scan_quoted(s, i, b);
            push(out, i - start, TokenKind::String);
            continue;
        }
        if matches!(b, b'&' | b'*')
            && i + 1 < bytes.len()
            && (is_ident_char(bytes[i + 1]) || bytes[i + 1] == b'-')
        {
            let start = i;
            i += 1;
            while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'-') {
                i += 1;
            }
            push(out, i - start, TokenKind::Type);
            continue;
        }
        let at_val_boundary = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b'[' | b'{' | b',' | b':');
        if at_val_boundary && b == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let start = i;
            i = scan_number(bytes, i + 1);
            push(out, i - start, TokenKind::Number);
            continue;
        }
        if at_val_boundary && b.is_ascii_digit() {
            let start = i;
            i = scan_number(bytes, i);
            push(out, i - start, TokenKind::Number);
            continue;
        }
        if at_val_boundary
            && matches!(b, b'~' | b'|' | b'>')
            && (i + 1 >= bytes.len()
                || bytes[i + 1].is_ascii_whitespace()
                || matches!(bytes[i + 1], b'-' | b'+' | b',' | b']' | b'}'))
        {
            push(out, 1, TokenKind::Keyword);
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'-') {
                i += 1;
            }
            let word = &s[start..i];
            let followed_by_delim = i >= bytes.len()
                || bytes[i].is_ascii_whitespace()
                || matches!(bytes[i], b',' | b']' | b'}' | b'#');
            let kind = if at_val_boundary
                && followed_by_delim
                && matches!(
                    word.to_ascii_lowercase().as_str(),
                    "true" | "false" | "null" | "yes" | "no" | "on" | "off"
                ) {
                TokenKind::Keyword
            } else {
                TokenKind::Plain
            };
            push(out, i - start, kind);
            continue;
        }
        let step = next_char_len(s, i);
        push(out, step, TokenKind::Plain);
        i += step;
    }
}

fn highlight_toml(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    let bytes = code.as_bytes();
    let mut i = 0;
    let mut at_line_start = true;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            push(out, 1, TokenKind::Plain);
            i += 1;
            at_line_start = true;
            continue;
        }
        if matches!(b, b' ' | b'\t' | b'\r') {
            push(out, 1, TokenKind::Plain);
            i += 1;
            continue;
        }
        if b == b'#' {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            i = end;
            at_line_start = false;
            continue;
        }
        if at_line_start && b == b'[' {
            at_line_start = false;
            let open_len = if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                2
            } else {
                1
            };
            push(out, open_len, TokenKind::Plain);
            i += open_len;
            let name_start = i;
            while i < bytes.len() && bytes[i] != b']' && bytes[i] != b'\n' {
                i += next_char_len(code, i);
            }
            push(out, i - name_start, TokenKind::Tag);
            while i < bytes.len() && bytes[i] == b']' {
                push(out, 1, TokenKind::Plain);
                i += 1;
            }
            continue;
        }
        if code[i..].starts_with("\"\"\"") || code[i..].starts_with("'''") {
            at_line_start = false;
            let start = i;
            i = scan_triple_quoted(code, i, b);
            push(out, i - start, TokenKind::String);
            continue;
        }
        if at_line_start && let Some(key_len) = find_toml_key_before_eq(&code[i..]) {
            at_line_start = false;
            push(out, key_len, TokenKind::Attr);
            i += key_len;
            continue;
        }
        at_line_start = false;
        if b == b'"' || b == b'\'' {
            let start = i;
            i = scan_quoted(code, i, b);
            push(out, i - start, TokenKind::String);
            continue;
        }
        if (b.is_ascii_digit()
            || (matches!(b, b'-' | b'+') && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()))
            && (i == 0 || !is_ident_char(bytes[i - 1]))
        {
            let start = i;
            let num_start = if matches!(b, b'-' | b'+') { i + 1 } else { i };
            i = scan_number(bytes, num_start);
            push(out, i - start, TokenKind::Number);
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let kind = match &code[start..i] {
                "true" | "false" | "inf" | "nan" => TokenKind::Keyword,
                _ => TokenKind::Plain,
            };
            push(out, i - start, kind);
            continue;
        }
        let step = next_char_len(code, i);
        push(out, step, TokenKind::Plain);
        i += step;
    }
}

fn find_toml_key_before_eq(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.') {
            i += 1;
        } else if b == b'"' || b == b'\'' {
            i = scan_quoted(s, i, b);
        } else {
            break;
        }
    }
    if i == 0 {
        return None;
    }
    let mut look = i;
    while look < bytes.len() && matches!(bytes[look], b' ' | b'\t') {
        look += 1;
    }
    (look < bytes.len() && bytes[look] == b'=').then_some(i)
}

fn highlight_css(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    let bytes = code.as_bytes();
    let mut i = 0;
    let mut brace_depth: usize = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if code[i..].starts_with("/*") {
            let end = code[i + 2..]
                .find("*/")
                .map(|off| i + 2 + off + 2)
                .unwrap_or(bytes.len());
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if code[i..].starts_with("//") {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let start = i;
            i = scan_quoted(code, i, b);
            push(out, i - start, TokenKind::String);
            continue;
        }
        if b == b'{' {
            brace_depth += 1;
            push(out, 1, TokenKind::Plain);
            i += 1;
            continue;
        }
        if b == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            push(out, 1, TokenKind::Plain);
            i += 1;
            continue;
        }
        if b == b'@' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'-') {
                i += 1;
            }
            push(out, i - start, TokenKind::Keyword);
            continue;
        }
        if b == b'!'
            && code[i..]
                .get(..10)
                .is_some_and(|s| s.eq_ignore_ascii_case("!important"))
        {
            push(out, 10, TokenKind::Keyword);
            i += 10;
            continue;
        }
        if b == b'$'
            && i + 1 < bytes.len()
            && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
        {
            let start = i;
            i += 1;
            while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'-') {
                i += 1;
            }
            push(out, i - start, TokenKind::Attr);
            continue;
        }
        if code[i..].starts_with("--")
            && i + 2 < bytes.len()
            && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
        {
            let start = i;
            i += 2;
            while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'-') {
                i += 1;
            }
            push(out, i - start, TokenKind::Attr);
            continue;
        }
        if b == b'#' && i + 1 < bytes.len() {
            if brace_depth > 0 && bytes[i + 1].is_ascii_hexdigit() {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                    i += 1;
                }
                push(out, i - start, TokenKind::Number);
                continue;
            }
            if bytes[i + 1].is_ascii_alphabetic() || matches!(bytes[i + 1], b'_' | b'-') {
                let start = i;
                i += 1;
                while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'-') {
                    i += 1;
                }
                push(out, i - start, TokenKind::Type);
                continue;
            }
        }
        if b == b'.'
            && i + 1 < bytes.len()
            && (bytes[i + 1].is_ascii_alphabetic() || matches!(bytes[i + 1], b'_' | b'-'))
        {
            let start = i;
            i += 1;
            while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'-') {
                i += 1;
            }
            push(out, i - start, TokenKind::Tag);
            continue;
        }
        if (b.is_ascii_digit()
            || (b == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()))
            && (i == 0 || !is_ident_char(bytes[i - 1]))
        {
            let start = i;
            if b == b'.' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            } else {
                i = scan_number(bytes, i);
            }
            if i < bytes.len() && bytes[i] == b'%' {
                i += 1;
            } else {
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
            }
            push(out, i - start, TokenKind::Number);
            continue;
        }
        if b.is_ascii_alphabetic()
            || b == b'_'
            || (b == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic())
        {
            let start = i;
            while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'-') {
                i += 1;
            }
            let mut look = i;
            while look < bytes.len() && matches!(bytes[look], b' ' | b'\t') {
                look += 1;
            }
            let is_prop = brace_depth > 0
                && look < bytes.len()
                && bytes[look] == b':'
                && bytes.get(look + 1) != Some(&b':');
            let kind = if is_prop {
                TokenKind::Attr
            } else if brace_depth == 0 {
                TokenKind::Tag
            } else {
                TokenKind::Plain
            };
            push(out, i - start, kind);
            continue;
        }
        let step = next_char_len(code, i);
        push(out, step, TokenKind::Plain);
        i += step;
    }
}

fn highlight_markdown(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    let mut in_fence = false;
    for line in code.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let eol_len = line.len() - body.len();
        let trimmed = body.trim_start();
        let indent = body.len() - trimmed.len();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            push(out, indent, TokenKind::Plain);
            push(out, trimmed.len(), TokenKind::Keyword);
            push(out, eol_len, TokenKind::Plain);
            continue;
        }
        if in_fence {
            push(out, body.len(), TokenKind::String);
            push(out, eol_len, TokenKind::Plain);
            continue;
        }
        if trimmed.starts_with('#') {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if hashes <= 6
                && (hashes == trimmed.len() || matches!(trimmed.as_bytes()[hashes], b' ' | b'\t'))
            {
                push(out, indent, TokenKind::Plain);
                push(out, trimmed.len(), TokenKind::Tag);
                push(out, eol_len, TokenKind::Plain);
                continue;
            }
        }
        if trimmed.starts_with('>') {
            push(out, indent, TokenKind::Plain);
            push(out, trimmed.len(), TokenKind::Comment);
            push(out, eol_len, TokenKind::Plain);
            continue;
        }
        if is_markdown_hr(trimmed) {
            push(out, indent, TokenKind::Plain);
            push(out, trimmed.len(), TokenKind::Keyword);
            push(out, eol_len, TokenKind::Plain);
            continue;
        }

        push(out, indent, TokenKind::Plain);
        let mut rest = trimmed;
        if let Some(marker_len) = markdown_list_marker_len(rest) {
            push(out, marker_len, TokenKind::Keyword);
            rest = &rest[marker_len..];
        }
        highlight_markdown_inline(rest, out);
        push(out, eol_len, TokenKind::Plain);
    }
}

fn is_markdown_hr(s: &str) -> bool {
    let mut marker: Option<u8> = None;
    let mut count = 0usize;
    for b in s.bytes() {
        if matches!(b, b' ' | b'\t') {
            continue;
        }
        if matches!(b, b'-' | b'*' | b'_') {
            match marker {
                None => marker = Some(b),
                Some(m) if m != b => return false,
                Some(_) => {}
            }
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

fn markdown_list_marker_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'-' | b'*' | b'+') && bytes[1] == b' ' {
        return Some(2);
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0
        && digits + 1 < bytes.len()
        && matches!(bytes[digits], b'.' | b')')
        && bytes[digits + 1] == b' '
    {
        return Some(digits + 2);
    }
    None
}

fn highlight_markdown_inline(s: &str, out: &mut Vec<(usize, TokenKind)>) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            let ticks = s[i..].bytes().take_while(|&b| b == b'`').count();
            let delim = &s[i..i + ticks];
            if let Some(off) = s[i + ticks..].find(delim) {
                let end = i + ticks + off + ticks;
                push(out, end - start, TokenKind::String);
                i = end;
            } else {
                push(out, ticks, TokenKind::Plain);
                i += ticks;
            }
            continue;
        }
        if bytes[i] == b'['
            && let Some(mid) = s[i + 1..].find("](")
            && !s[i + 1..i + 1 + mid].contains(['[', ']'])
            && let Some(close) = s[i + 1 + mid + 2..].find(')')
        {
            let label_len = mid;
            let url_len = close;
            push(out, 1, TokenKind::Plain);
            push(out, label_len, TokenKind::Attr);
            push(out, 2, TokenKind::Plain);
            push(out, url_len, TokenKind::String);
            push(out, 1, TokenKind::Plain);
            i += 1 + label_len + 2 + url_len + 1;
            continue;
        }
        if s[i..].starts_with("**")
            && let Some(off) = s[i + 2..].find("**")
            && off > 0
        {
            let end = i + 2 + off + 2;
            push(out, end - i, TokenKind::Keyword);
            i = end;
            continue;
        }
        let step = next_char_len(s, i);
        push(out, step, TokenKind::Plain);
        i += step;
    }
}

fn highlight_dockerfile(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    for line in code.split_inclusive('\n') {
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        push(out, i, TokenKind::Plain);
        if i >= bytes.len() {
            continue;
        }
        if bytes[i] == b'#' {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            push(out, bytes.len() - end, TokenKind::Plain);
            continue;
        }
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word = &line[start..i];
            let kind = if matches!(
                word.to_ascii_uppercase().as_str(),
                "FROM"
                    | "RUN"
                    | "CMD"
                    | "LABEL"
                    | "MAINTAINER"
                    | "EXPOSE"
                    | "ENV"
                    | "ADD"
                    | "COPY"
                    | "ENTRYPOINT"
                    | "VOLUME"
                    | "USER"
                    | "WORKDIR"
                    | "ARG"
                    | "ONBUILD"
                    | "STOPSIGNAL"
                    | "HEALTHCHECK"
                    | "SHELL"
            ) {
                TokenKind::Keyword
            } else {
                TokenKind::Plain
            };
            push(out, i - start, kind);
        }
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' || b == b'\'' {
                let start = i;
                i = scan_quoted(line, i, b);
                push(out, i - start, TokenKind::String);
                continue;
            }
            if b == b'$' {
                let end = scan_dollar_var(line, i);
                push(
                    out,
                    end - i,
                    if end - i > 1 {
                        TokenKind::Attr
                    } else {
                        TokenKind::Plain
                    },
                );
                i = end;
                continue;
            }
            if b == b'-'
                && (i == 0 || bytes[i - 1].is_ascii_whitespace())
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'-'
            {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_'))
                {
                    i += 1;
                }
                push(out, i - start, TokenKind::Type);
                continue;
            }
            if b.is_ascii_digit() && (i == 0 || !is_ident_char(bytes[i - 1])) {
                let start = i;
                i = scan_number(bytes, i);
                push(out, i - start, TokenKind::Number);
                continue;
            }
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                let kind = if line[start..i].eq_ignore_ascii_case("AS") {
                    TokenKind::Keyword
                } else {
                    TokenKind::Plain
                };
                push(out, i - start, kind);
                continue;
            }
            let step = next_char_len(line, i);
            push(out, step, TokenKind::Plain);
            i += step;
        }
    }
}

fn is_http_method_line(line: &str) -> bool {
    let Some((method, _)) = line.split_once(' ') else {
        return false;
    };
    matches!(
        method,
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS" | "TRACE" | "CONNECT"
    )
}

fn looks_like_log_line(line: &str) -> bool {
    let bytes = line.as_bytes();
    let has_iso_date = bytes.windows(10).any(|w| {
        w[0].is_ascii_digit()
            && w[1].is_ascii_digit()
            && w[2].is_ascii_digit()
            && w[3].is_ascii_digit()
            && w[4] == b'-'
            && w[5].is_ascii_digit()
            && w[6].is_ascii_digit()
            && w[7] == b'-'
            && w[8].is_ascii_digit()
            && w[9].is_ascii_digit()
    });
    if !has_iso_date {
        return false;
    }
    line.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| {
        matches!(
            tok.to_ascii_uppercase().as_str(),
            "ERROR" | "WARN" | "WARNING" | "INFO" | "DEBUG" | "TRACE" | "FATAL" | "CRIT"
        )
    })
}

fn scan_iso_timestamp(bytes: &[u8], i: usize) -> Option<usize> {
    // Matches `YYYY-MM-DD[T ]HH:MM:SS[.fff][Z|±HH:MM]` or `HH:MM:SS[.fff]`.
    if i + 10 <= bytes.len()
        && bytes[i].is_ascii_digit()
        && bytes[i + 1].is_ascii_digit()
        && bytes[i + 2].is_ascii_digit()
        && bytes[i + 3].is_ascii_digit()
        && bytes[i + 4] == b'-'
        && bytes[i + 5].is_ascii_digit()
        && bytes[i + 6].is_ascii_digit()
        && bytes[i + 7] == b'-'
        && bytes[i + 8].is_ascii_digit()
        && bytes[i + 9].is_ascii_digit()
    {
        let mut j = i + 10;
        if j + 9 <= bytes.len()
            && matches!(bytes[j], b'T' | b't' | b' ')
            && bytes[j + 1].is_ascii_digit()
            && bytes[j + 2].is_ascii_digit()
            && bytes[j + 3] == b':'
            && bytes[j + 4].is_ascii_digit()
            && bytes[j + 5].is_ascii_digit()
            && bytes[j + 6] == b':'
            && bytes[j + 7].is_ascii_digit()
            && bytes[j + 8].is_ascii_digit()
        {
            j += 9;
            if j < bytes.len() && matches!(bytes[j], b'.' | b',') {
                let frac_start = j + 1;
                let mut k = frac_start;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                if k > frac_start {
                    j = k;
                }
            }
            if j < bytes.len() && matches!(bytes[j], b'Z' | b'z') {
                j += 1;
            } else if j + 6 <= bytes.len()
                && matches!(bytes[j], b'+' | b'-')
                && bytes[j + 1].is_ascii_digit()
                && bytes[j + 2].is_ascii_digit()
                && bytes[j + 3] == b':'
                && bytes[j + 4].is_ascii_digit()
                && bytes[j + 5].is_ascii_digit()
            {
                j += 6;
            }
        }
        return Some(j);
    }
    if i + 8 <= bytes.len()
        && bytes[i].is_ascii_digit()
        && bytes[i + 1].is_ascii_digit()
        && bytes[i + 2] == b':'
        && bytes[i + 3].is_ascii_digit()
        && bytes[i + 4].is_ascii_digit()
        && bytes[i + 5] == b':'
        && bytes[i + 6].is_ascii_digit()
        && bytes[i + 7].is_ascii_digit()
    {
        let mut j = i + 8;
        if j < bytes.len() && matches!(bytes[j], b'.' | b',') {
            let frac_start = j + 1;
            let mut k = frac_start;
            while k < bytes.len() && bytes[k].is_ascii_digit() {
                k += 1;
            }
            if k > frac_start {
                j = k;
            }
        }
        return Some(j);
    }
    None
}

fn highlight_log(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit()
            && (i == 0 || !is_ident_char(bytes[i - 1]))
            && let Some(end) = scan_iso_timestamp(bytes, i)
        {
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let start = i;
            i = scan_quoted(code, i, b);
            push(out, i - start, TokenKind::String);
            continue;
        }
        if b.is_ascii_digit() && (i == 0 || !is_ident_char(bytes[i - 1])) {
            let start = i;
            i = scan_number(bytes, i);
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            push(out, i - start, TokenKind::Number);
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (is_ident_char(bytes[i]) || matches!(bytes[i], b'-' | b'.')) {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'=' {
                push(out, i - start, TokenKind::Attr);
                continue;
            }
            let word = &code[start..i];
            let kind = match word.to_ascii_uppercase().as_str() {
                "ERROR" | "ERR" | "FATAL" | "PANIC" | "CRIT" | "CRITICAL" => TokenKind::DiffDel,
                "WARN" | "WARNING" => TokenKind::Tag,
                "INFO" | "NOTICE" => TokenKind::DiffAdd,
                "DEBUG" | "TRACE" => TokenKind::Comment,
                "TRUE" | "FALSE" | "NULL" => TokenKind::Keyword,
                _ => TokenKind::Plain,
            };
            push(out, i - start, kind);
            continue;
        }
        let step = next_char_len(code, i);
        push(out, step, TokenKind::Plain);
        i += step;
    }
}

fn highlight_ini(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    for line in code.split_inclusive('\n') {
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        push(out, i, TokenKind::Plain);
        if i >= bytes.len() {
            continue;
        }
        if matches!(bytes[i], b'#' | b';') {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            push(out, bytes.len() - end, TokenKind::Plain);
            continue;
        }
        if bytes[i] == b'[' {
            push(out, 1, TokenKind::Plain);
            i += 1;
            let name_start = i;
            while i < bytes.len() && bytes[i] != b']' && bytes[i] != b'\n' {
                i += next_char_len(line, i);
            }
            push(out, i - name_start, TokenKind::Tag);
            push(out, bytes.len() - i, TokenKind::Plain);
            continue;
        }
        if line[i..].starts_with("export ") || line[i..].starts_with("export\t") {
            push(out, 6, TokenKind::Keyword);
            i += 6;
            let ws_start = i;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            push(out, i - ws_start, TokenKind::Plain);
        }
        if let Some(eq_off) = line[i..].find('=')
            && eq_off > 0
            && !line[i..i + eq_off].contains('\n')
        {
            let key_raw = &line[i..i + eq_off];
            let key_trimmed = key_raw.trim_end();
            push(out, key_trimmed.len(), TokenKind::Attr);
            push(out, eq_off - key_trimmed.len() + 1, TokenKind::Plain);
            i += eq_off + 1;
        }
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t')) {
                let end = scan_to_eol(bytes, i);
                push(out, end - i, TokenKind::Comment);
                i = end;
                continue;
            }
            if b == b'"' || b == b'\'' {
                let start = i;
                i = scan_quoted(line, i, b);
                push(out, i - start, TokenKind::String);
                continue;
            }
            if b == b'$' {
                let end = scan_dollar_var(line, i);
                push(
                    out,
                    end - i,
                    if end - i > 1 {
                        TokenKind::Attr
                    } else {
                        TokenKind::Plain
                    },
                );
                i = end;
                continue;
            }
            if b.is_ascii_digit()
                && (i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'=')
            {
                let start = i;
                let end = scan_number(bytes, i);
                if end >= bytes.len() || bytes[end].is_ascii_whitespace() || bytes[end] == b'#' {
                    push(out, end - start, TokenKind::Number);
                    i = end;
                    continue;
                }
            }
            if b.is_ascii_alphabetic()
                && (i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'=')
            {
                let start = i;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                let word = &line[start..i];
                let at_end = i >= bytes.len() || bytes[i].is_ascii_whitespace() || bytes[i] == b'#';
                let kind = if at_end
                    && matches!(
                        word.to_ascii_lowercase().as_str(),
                        "true" | "false" | "yes" | "no" | "on" | "off"
                    ) {
                    TokenKind::Keyword
                } else {
                    TokenKind::Plain
                };
                push(out, i - start, kind);
                continue;
            }
            let step = next_char_len(line, i);
            push(out, step, TokenKind::Plain);
            i += step;
        }
    }
}

fn highlight_http(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    let mut in_body = false;
    for line in code.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let eol_len = line.len() - body.len();
        let trimmed = body.trim();

        if trimmed.starts_with("###") {
            in_body = false;
            push(out, body.len(), TokenKind::Comment);
            push(out, eol_len, TokenKind::Plain);
            continue;
        }
        if in_body {
            if trimmed.starts_with('<') {
                highlight_xml(line, out);
            } else {
                highlight_json(line, out);
            }
            continue;
        }
        if trimmed.is_empty() {
            in_body = true;
            push(out, line.len(), TokenKind::Plain);
            continue;
        }
        if trimmed.starts_with('#') || trimmed.starts_with("//") {
            push(out, body.len(), TokenKind::Comment);
            push(out, eol_len, TokenKind::Plain);
            continue;
        }
        if body.starts_with("HTTP/") {
            let mut i = 0;
            let bytes = body.as_bytes();
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            push(out, i, TokenKind::Type);
            let ws_start = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            push(out, i - ws_start, TokenKind::Plain);
            let code_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > code_start {
                let status_kind = match bytes[code_start] {
                    b'2' | b'3' => TokenKind::DiffAdd,
                    b'4' | b'5' => TokenKind::DiffDel,
                    _ => TokenKind::Number,
                };
                push(out, i - code_start, status_kind);
            }
            push(out, body.len() - i + eol_len, TokenKind::Plain);
            continue;
        }
        if is_http_method_line(body)
            && let Some(sp) = body.find(' ')
        {
            push(out, sp, TokenKind::Keyword);
            push(out, 1, TokenKind::Plain);
            let rest = &body[sp + 1..];
            if let Some(proto_off) = rest.rfind(" HTTP/") {
                push(out, proto_off, TokenKind::String);
                push(out, 1, TokenKind::Plain);
                push(out, rest.len() - proto_off - 1, TokenKind::Type);
            } else {
                push(out, rest.len(), TokenKind::String);
            }
            push(out, eol_len, TokenKind::Plain);
            continue;
        }
        if let Some(colon) = body.find(':')
            && colon > 0
            && body[..colon]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            push(out, colon, TokenKind::Attr);
            push(out, 1, TokenKind::Plain);
            let val = &body[colon + 1..];
            let ws = val.len() - val.trim_start().len();
            push(out, ws, TokenKind::Plain);
            push(out, val.len() - ws, TokenKind::String);
            push(out, eol_len, TokenKind::Plain);
            continue;
        }
        push(out, line.len(), TokenKind::Plain);
    }
}

fn highlight_makefile(code: &str, out: &mut Vec<(usize, TokenKind)>) {
    for line in code.split_inclusive('\n') {
        let bytes = line.as_bytes();
        let mut i = 0;
        let indented = !bytes.is_empty() && matches!(bytes[0], b'\t' | b' ');
        while i < bytes.len() && matches!(bytes[i], b'\t' | b' ') {
            i += 1;
        }
        push(out, i, TokenKind::Plain);
        if i >= bytes.len() {
            continue;
        }
        if bytes[i] == b'#' {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            push(out, bytes.len() - end, TokenKind::Plain);
            continue;
        }
        if !indented {
            let word_end = line[i..]
                .find(|c: char| c.is_ascii_whitespace() || matches!(c, ':' | '=' | '?' | '+'))
                .map(|off| i + off)
                .unwrap_or(bytes.len());
            let first_word = &line[i..word_end];
            if matches!(
                first_word,
                "include"
                    | "-include"
                    | "sinclude"
                    | "export"
                    | "unexport"
                    | "override"
                    | "define"
                    | "endef"
                    | "ifeq"
                    | "ifneq"
                    | "ifdef"
                    | "ifndef"
                    | "else"
                    | "endif"
                    | "alias"
                    | "set"
                    | "import"
                    | ".PHONY"
                    | ".DEFAULT_GOAL"
                    | ".SUFFIXES"
            ) {
                push(out, word_end - i, TokenKind::Keyword);
                i = word_end;
            } else if let Some((head_len, kind)) = classify_make_line_head(&line[i..]) {
                push(out, head_len, kind);
                i += head_len;
            }
        }
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
                let end = scan_to_eol(bytes, i);
                push(out, end - i, TokenKind::Comment);
                i = end;
                continue;
            }
            if b == b'"' || b == b'\'' {
                let start = i;
                i = scan_quoted(line, i, b);
                push(out, i - start, TokenKind::String);
                continue;
            }
            if b == b'$' {
                let end = scan_make_var(line, i);
                push(
                    out,
                    end - i,
                    if end - i > 1 {
                        TokenKind::Attr
                    } else {
                        TokenKind::Plain
                    },
                );
                i = end;
                continue;
            }
            if b == b'-'
                && (i == 0 || bytes[i - 1].is_ascii_whitespace())
                && i + 1 < bytes.len()
                && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'-')
            {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_'))
                {
                    i += 1;
                }
                push(out, i - start, TokenKind::Type);
                continue;
            }
            let step = next_char_len(line, i);
            push(out, step, TokenKind::Plain);
            i += step;
        }
    }
}

fn classify_make_line_head(s: &str) -> Option<(usize, TokenKind)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'\n' | b'\r' | b'#') {
            return None;
        }
        if b == b':' {
            if bytes.get(i + 1) == Some(&b'=') {
                let trimmed = s[..i].trim_end();
                return (!trimmed.is_empty()).then_some((trimmed.len(), TokenKind::Attr));
            }
            let trimmed = s[..i].trim_end();
            return (!trimmed.is_empty()).then_some((trimmed.len(), TokenKind::Tag));
        }
        if b == b'=' {
            let lhs = s[..i].trim_end_matches([' ', '\t', '?', '+']);
            return (!lhs.is_empty()).then_some((lhs.len(), TokenKind::Attr));
        }
        i += next_char_len(s, i);
    }
    None
}

fn highlight_code(lang: Lang, code: &str, out: &mut Vec<(usize, TokenKind)>) {
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];

        // PHP open/close tags (`<?php`, `?>`).
        if lang == Lang::Php {
            if code[i..].starts_with("<?php") {
                push(out, 5, TokenKind::Tag);
                i += 5;
                continue;
            }
            if code[i..].starts_with("?>") {
                push(out, 2, TokenKind::Tag);
                i += 2;
                continue;
            }
        }

        // Line & block comments.
        if matches!(
            lang,
            Lang::Rust
                | Lang::Js
                | Lang::CSharp
                | Lang::Go
                | Lang::Cpp
                | Lang::Java
                | Lang::Kotlin
                | Lang::Swift
                | Lang::Hcl
                | Lang::Proto
                | Lang::Php
                | Lang::Scala
                | Lang::Zig
        ) && code[i..].starts_with("//")
        {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if matches!(
            lang,
            Lang::Rust
                | Lang::Js
                | Lang::Sql
                | Lang::CSharp
                | Lang::Go
                | Lang::Cpp
                | Lang::Java
                | Lang::Kotlin
                | Lang::Swift
                | Lang::Hcl
                | Lang::Proto
                | Lang::Nix
                | Lang::Php
                | Lang::Scala
        ) && code[i..].starts_with("/*")
        {
            let end = code[i + 2..]
                .find("*/")
                .map(|off| i + 2 + off + 2)
                .unwrap_or(bytes.len());
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if lang == Lang::PowerShell && code[i..].starts_with("<#") {
            let end = code[i + 2..]
                .find("#>")
                .map(|off| i + 2 + off + 2)
                .unwrap_or(bytes.len());
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if lang == Lang::Lua && code[i..].starts_with("--[[") {
            let end = code[i + 4..]
                .find("]]")
                .map(|off| i + 4 + off + 2)
                .unwrap_or(bytes.len());
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if matches!(lang, Lang::Sql | Lang::Lua) && code[i..].starts_with("--") {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }
        if matches!(
            lang,
            Lang::Python
                | Lang::Shell
                | Lang::Ruby
                | Lang::Hcl
                | Lang::Graphql
                | Lang::Nix
                | Lang::PowerShell
                | Lang::Php
                | Lang::Elixir
                | Lang::Nginx
        ) && b == b'#'
        {
            let end = scan_to_eol(bytes, i);
            push(out, end - i, TokenKind::Comment);
            i = end;
            continue;
        }

        // C/C++ preprocessor directives (`#include`, `#define`, `#pragma`, ...).
        if lang == Lang::Cpp
            && b == b'#'
            && i + 1 < bytes.len()
            && bytes[i + 1].is_ascii_alphabetic()
        {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            push(out, i - start, TokenKind::Keyword);
            continue;
        }

        // Annotations / attributes / builtins / directives (`@Override`, `@import`, `@doc`).
        if matches!(
            lang,
            Lang::Java
                | Lang::Kotlin
                | Lang::Swift
                | Lang::Python
                | Lang::Graphql
                | Lang::Elixir
                | Lang::Scala
                | Lang::Zig
        ) && b == b'@'
            && i + 1 < bytes.len()
            && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
        {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            push(out, i - start, TokenKind::Attr);
            continue;
        }

        // Ruby symbols & Elixir atoms (`:ok`, `:user_id`), excluding `Foo::Bar` and `a:b`.
        if matches!(lang, Lang::Ruby | Lang::Elixir)
            && b == b':'
            && (i == 0 || (bytes[i - 1] != b':' && !is_ident_char(bytes[i - 1])))
            && i + 1 < bytes.len()
            && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
        {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            push(out, i - start, TokenKind::Attr);
            continue;
        }

        // Nix multiline indented strings (`''...''`).
        if lang == Lang::Nix && code[i..].starts_with("''") {
            let start = i;
            i = scan_nix_indented_string(code, i);
            push(out, i - start, TokenKind::String);
            continue;
        }

        // Triple-quoted strings / text blocks (`"""..."""`, `'''...'''`).
        if matches!(
            lang,
            Lang::Python
                | Lang::Java
                | Lang::Kotlin
                | Lang::Swift
                | Lang::Graphql
                | Lang::Elixir
                | Lang::Scala
        ) && (code[i..].starts_with("\"\"\"")
            || (lang == Lang::Python && code[i..].starts_with("'''")))
        {
            let start = i;
            i = scan_triple_quoted(code, i, b);
            push(out, i - start, TokenKind::String);
            continue;
        }

        // Strings (note: Rust lifetimes like `'a` are not strings; Go backticks are raw).
        if b == b'`' && lang == Lang::Go {
            let start = i;
            i = scan_raw_backtick(code, i);
            push(out, i - start, TokenKind::String);
            continue;
        }
        if b == b'"' || (b == b'`' && lang == Lang::Js) {
            let start = i;
            i = scan_quoted(code, i, b);
            push(out, i - start, TokenKind::String);
            continue;
        }
        if b == b'\'' {
            if lang == Lang::Rust {
                // Character literal `'x'` / `'\n'` vs lifetime `'a` / `'static`.
                if let Some(end) = scan_rust_char_or_lifetime(code, i) {
                    let kind = if bytes.get(end - 1) == Some(&b'\'') && end - i >= 3 {
                        TokenKind::String
                    } else {
                        TokenKind::Type
                    };
                    push(out, end - i, kind);
                    i = end;
                    continue;
                }
            } else if !matches!(lang, Lang::Swift | Lang::Hcl | Lang::Graphql | Lang::Nix) {
                let start = i;
                i = scan_quoted(code, i, b'\'');
                push(out, i - start, TokenKind::String);
                continue;
            }
        }

        // Variables ($VAR / ${VAR}) and CLI/PowerShell flags (--flag / -Flag).
        if matches!(
            lang,
            Lang::Shell | Lang::Graphql | Lang::PowerShell | Lang::Php | Lang::Nginx
        ) && b == b'$'
        {
            let end = scan_dollar_var(code, i);
            push(
                out,
                end - i,
                if end - i > 1 {
                    TokenKind::Attr
                } else {
                    TokenKind::Plain
                },
            );
            i = end;
            continue;
        }
        if matches!(lang, Lang::Shell | Lang::PowerShell)
            && b == b'-'
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && i + 1 < bytes.len()
            && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'-')
        {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_'))
            {
                i += 1;
            }
            push(out, i - start, TokenKind::Type);
            continue;
        }

        // Numbers.
        if b.is_ascii_digit() && (i == 0 || !is_ident_char(bytes[i - 1])) {
            let start = i;
            i = scan_number(bytes, i);
            push(out, i - start, TokenKind::Number);
            continue;
        }

        // Identifiers, keywords, and types.
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &code[start..i];
            let kind = classify_word(lang, word);
            push(out, i - start, kind);
            continue;
        }

        let step = next_char_len(code, i);
        push(out, step, TokenKind::Plain);
        i += step;
    }
}

fn classify_word(lang: Lang, word: &str) -> TokenKind {
    match lang {
        Lang::Rust => {
            if matches!(
                word,
                "as" | "async"
                    | "await"
                    | "break"
                    | "const"
                    | "continue"
                    | "crate"
                    | "dyn"
                    | "else"
                    | "enum"
                    | "extern"
                    | "false"
                    | "fn"
                    | "for"
                    | "if"
                    | "impl"
                    | "in"
                    | "let"
                    | "loop"
                    | "match"
                    | "mod"
                    | "move"
                    | "mut"
                    | "pub"
                    | "ref"
                    | "return"
                    | "self"
                    | "static"
                    | "struct"
                    | "super"
                    | "trait"
                    | "true"
                    | "type"
                    | "unsafe"
                    | "use"
                    | "where"
                    | "while"
            ) {
                TokenKind::Keyword
            } else if matches!(
                word,
                "bool"
                    | "char"
                    | "str"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "f32"
                    | "f64"
                    | "Self"
            ) || is_pascal_case(word)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Js => {
            if matches!(
                word,
                "as" | "async"
                    | "await"
                    | "break"
                    | "case"
                    | "catch"
                    | "class"
                    | "const"
                    | "continue"
                    | "default"
                    | "delete"
                    | "do"
                    | "else"
                    | "enum"
                    | "export"
                    | "extends"
                    | "false"
                    | "finally"
                    | "for"
                    | "from"
                    | "function"
                    | "if"
                    | "implements"
                    | "import"
                    | "in"
                    | "instanceof"
                    | "interface"
                    | "let"
                    | "new"
                    | "null"
                    | "of"
                    | "private"
                    | "public"
                    | "readonly"
                    | "return"
                    | "static"
                    | "super"
                    | "switch"
                    | "this"
                    | "throw"
                    | "true"
                    | "try"
                    | "type"
                    | "typeof"
                    | "undefined"
                    | "var"
                    | "void"
                    | "while"
                    | "yield"
            ) {
                TokenKind::Keyword
            } else if is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Python => {
            if matches!(
                word,
                "False"
                    | "None"
                    | "True"
                    | "and"
                    | "as"
                    | "assert"
                    | "async"
                    | "await"
                    | "break"
                    | "class"
                    | "continue"
                    | "def"
                    | "del"
                    | "elif"
                    | "else"
                    | "except"
                    | "finally"
                    | "for"
                    | "from"
                    | "global"
                    | "if"
                    | "import"
                    | "in"
                    | "is"
                    | "lambda"
                    | "nonlocal"
                    | "not"
                    | "or"
                    | "pass"
                    | "raise"
                    | "return"
                    | "try"
                    | "while"
                    | "with"
                    | "yield"
            ) {
                TokenKind::Keyword
            } else if is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Shell => {
            if matches!(
                word,
                "if" | "then"
                    | "else"
                    | "elif"
                    | "fi"
                    | "for"
                    | "in"
                    | "do"
                    | "done"
                    | "while"
                    | "until"
                    | "case"
                    | "esac"
                    | "function"
                    | "export"
                    | "local"
                    | "return"
                    | "exit"
                    | "set"
                    | "unset"
                    | "echo"
                    | "cd"
                    | "sudo"
                    | "true"
                    | "false"
            ) {
                TokenKind::Keyword
            } else {
                TokenKind::Plain
            }
        }
        Lang::Sql => {
            let upper = word.to_ascii_uppercase();
            if matches!(
                upper.as_str(),
                "SELECT"
                    | "FROM"
                    | "WHERE"
                    | "INSERT"
                    | "INTO"
                    | "VALUES"
                    | "UPDATE"
                    | "SET"
                    | "DELETE"
                    | "CREATE"
                    | "DROP"
                    | "ALTER"
                    | "TABLE"
                    | "INDEX"
                    | "VIEW"
                    | "JOIN"
                    | "LEFT"
                    | "RIGHT"
                    | "INNER"
                    | "OUTER"
                    | "ON"
                    | "AS"
                    | "AND"
                    | "OR"
                    | "NOT"
                    | "IN"
                    | "IS"
                    | "NULL"
                    | "TRUE"
                    | "FALSE"
                    | "ORDER"
                    | "BY"
                    | "GROUP"
                    | "HAVING"
                    | "LIMIT"
                    | "OFFSET"
                    | "DISTINCT"
                    | "UNION"
                    | "ALL"
                    | "CASE"
                    | "WHEN"
                    | "THEN"
                    | "ELSE"
                    | "END"
                    | "PRIMARY"
                    | "KEY"
                    | "REFERENCES"
                    | "DEFAULT"
                    | "BEGIN"
                    | "COMMIT"
                    | "ROLLBACK"
            ) {
                TokenKind::Keyword
            } else if matches!(
                upper.as_str(),
                "INT"
                    | "INTEGER"
                    | "BIGINT"
                    | "TEXT"
                    | "VARCHAR"
                    | "BOOLEAN"
                    | "BOOL"
                    | "TIMESTAMP"
                    | "JSON"
                    | "JSONB"
                    | "UUID"
                    | "BLOB"
            ) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::CSharp => {
            if matches!(
                word,
                "abstract"
                    | "as"
                    | "async"
                    | "await"
                    | "base"
                    | "break"
                    | "case"
                    | "catch"
                    | "checked"
                    | "class"
                    | "const"
                    | "continue"
                    | "default"
                    | "delegate"
                    | "do"
                    | "else"
                    | "enum"
                    | "event"
                    | "explicit"
                    | "extern"
                    | "false"
                    | "finally"
                    | "fixed"
                    | "for"
                    | "foreach"
                    | "get"
                    | "goto"
                    | "if"
                    | "implicit"
                    | "in"
                    | "init"
                    | "interface"
                    | "internal"
                    | "is"
                    | "lock"
                    | "namespace"
                    | "new"
                    | "null"
                    | "operator"
                    | "out"
                    | "override"
                    | "params"
                    | "partial"
                    | "private"
                    | "protected"
                    | "public"
                    | "readonly"
                    | "record"
                    | "ref"
                    | "required"
                    | "return"
                    | "sealed"
                    | "set"
                    | "sizeof"
                    | "stackalloc"
                    | "static"
                    | "struct"
                    | "switch"
                    | "this"
                    | "throw"
                    | "true"
                    | "try"
                    | "typeof"
                    | "unchecked"
                    | "unsafe"
                    | "using"
                    | "var"
                    | "virtual"
                    | "void"
                    | "volatile"
                    | "where"
                    | "while"
                    | "with"
                    | "yield"
            ) {
                TokenKind::Keyword
            } else if matches!(
                word,
                "bool"
                    | "byte"
                    | "char"
                    | "decimal"
                    | "double"
                    | "dynamic"
                    | "float"
                    | "int"
                    | "long"
                    | "nint"
                    | "nuint"
                    | "object"
                    | "sbyte"
                    | "short"
                    | "string"
                    | "uint"
                    | "ulong"
                    | "ushort"
            ) || is_pascal_case(word)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Go => {
            if matches!(
                word,
                "break"
                    | "case"
                    | "chan"
                    | "const"
                    | "continue"
                    | "default"
                    | "defer"
                    | "else"
                    | "fallthrough"
                    | "false"
                    | "for"
                    | "func"
                    | "go"
                    | "goto"
                    | "if"
                    | "import"
                    | "interface"
                    | "iota"
                    | "map"
                    | "nil"
                    | "package"
                    | "range"
                    | "return"
                    | "select"
                    | "struct"
                    | "switch"
                    | "true"
                    | "type"
                    | "var"
            ) {
                TokenKind::Keyword
            } else if matches!(
                word,
                "any"
                    | "bool"
                    | "byte"
                    | "comparable"
                    | "complex64"
                    | "complex128"
                    | "error"
                    | "float32"
                    | "float64"
                    | "int"
                    | "int8"
                    | "int16"
                    | "int32"
                    | "int64"
                    | "rune"
                    | "string"
                    | "uint"
                    | "uint8"
                    | "uint16"
                    | "uint32"
                    | "uint64"
                    | "uintptr"
            ) || is_pascal_case(word)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Cpp => {
            if matches!(
                word,
                "alignas"
                    | "alignof"
                    | "asm"
                    | "auto"
                    | "break"
                    | "case"
                    | "catch"
                    | "class"
                    | "co_await"
                    | "co_return"
                    | "co_yield"
                    | "concept"
                    | "const"
                    | "const_cast"
                    | "consteval"
                    | "constexpr"
                    | "constinit"
                    | "continue"
                    | "default"
                    | "delete"
                    | "do"
                    | "dynamic_cast"
                    | "else"
                    | "enum"
                    | "explicit"
                    | "export"
                    | "extern"
                    | "false"
                    | "final"
                    | "for"
                    | "friend"
                    | "goto"
                    | "if"
                    | "inline"
                    | "mutable"
                    | "namespace"
                    | "new"
                    | "noexcept"
                    | "nullptr"
                    | "NULL"
                    | "operator"
                    | "override"
                    | "private"
                    | "protected"
                    | "public"
                    | "register"
                    | "reinterpret_cast"
                    | "requires"
                    | "return"
                    | "sizeof"
                    | "static"
                    | "static_assert"
                    | "static_cast"
                    | "struct"
                    | "switch"
                    | "template"
                    | "this"
                    | "throw"
                    | "true"
                    | "try"
                    | "typedef"
                    | "typeid"
                    | "typename"
                    | "union"
                    | "using"
                    | "virtual"
                    | "volatile"
                    | "while"
            ) {
                TokenKind::Keyword
            } else if matches!(
                word,
                "bool"
                    | "char"
                    | "char8_t"
                    | "char16_t"
                    | "char32_t"
                    | "double"
                    | "float"
                    | "int"
                    | "int8_t"
                    | "int16_t"
                    | "int32_t"
                    | "int64_t"
                    | "long"
                    | "ptrdiff_t"
                    | "short"
                    | "signed"
                    | "size_t"
                    | "ssize_t"
                    | "uint8_t"
                    | "uint16_t"
                    | "uint32_t"
                    | "uint64_t"
                    | "unsigned"
                    | "void"
                    | "wchar_t"
            ) || is_pascal_case(word)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Java => {
            if matches!(
                word,
                "abstract"
                    | "assert"
                    | "break"
                    | "case"
                    | "catch"
                    | "class"
                    | "const"
                    | "continue"
                    | "default"
                    | "do"
                    | "else"
                    | "enum"
                    | "extends"
                    | "false"
                    | "final"
                    | "finally"
                    | "for"
                    | "goto"
                    | "if"
                    | "implements"
                    | "import"
                    | "instanceof"
                    | "interface"
                    | "native"
                    | "new"
                    | "null"
                    | "package"
                    | "permits"
                    | "private"
                    | "protected"
                    | "public"
                    | "record"
                    | "return"
                    | "sealed"
                    | "static"
                    | "strictfp"
                    | "super"
                    | "switch"
                    | "synchronized"
                    | "this"
                    | "throw"
                    | "throws"
                    | "transient"
                    | "true"
                    | "try"
                    | "var"
                    | "void"
                    | "volatile"
                    | "while"
                    | "yield"
            ) {
                TokenKind::Keyword
            } else if matches!(
                word,
                "boolean" | "byte" | "char" | "double" | "float" | "int" | "long" | "short"
            ) || is_pascal_case(word)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Kotlin => {
            if matches!(
                word,
                "abstract"
                    | "actual"
                    | "annotation"
                    | "as"
                    | "break"
                    | "by"
                    | "catch"
                    | "class"
                    | "companion"
                    | "const"
                    | "constructor"
                    | "continue"
                    | "crossinline"
                    | "data"
                    | "do"
                    | "else"
                    | "enum"
                    | "expect"
                    | "external"
                    | "false"
                    | "final"
                    | "finally"
                    | "for"
                    | "fun"
                    | "if"
                    | "import"
                    | "in"
                    | "infix"
                    | "init"
                    | "inline"
                    | "inner"
                    | "interface"
                    | "internal"
                    | "is"
                    | "lateinit"
                    | "noinline"
                    | "null"
                    | "object"
                    | "open"
                    | "operator"
                    | "out"
                    | "override"
                    | "package"
                    | "private"
                    | "protected"
                    | "public"
                    | "reified"
                    | "return"
                    | "sealed"
                    | "super"
                    | "suspend"
                    | "tailrec"
                    | "this"
                    | "throw"
                    | "true"
                    | "try"
                    | "typealias"
                    | "val"
                    | "var"
                    | "vararg"
                    | "when"
                    | "where"
                    | "while"
            ) {
                TokenKind::Keyword
            } else if is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Swift => {
            if matches!(
                word,
                "actor"
                    | "any"
                    | "as"
                    | "associatedtype"
                    | "async"
                    | "await"
                    | "break"
                    | "case"
                    | "catch"
                    | "class"
                    | "continue"
                    | "default"
                    | "defer"
                    | "deinit"
                    | "do"
                    | "else"
                    | "enum"
                    | "extension"
                    | "fallthrough"
                    | "false"
                    | "fileprivate"
                    | "for"
                    | "func"
                    | "guard"
                    | "if"
                    | "import"
                    | "in"
                    | "indirect"
                    | "infix"
                    | "init"
                    | "inout"
                    | "internal"
                    | "is"
                    | "isolated"
                    | "let"
                    | "mutating"
                    | "nil"
                    | "nonisolated"
                    | "nonmutating"
                    | "open"
                    | "operator"
                    | "override"
                    | "postfix"
                    | "precedencegroup"
                    | "prefix"
                    | "private"
                    | "protocol"
                    | "public"
                    | "repeat"
                    | "required"
                    | "rethrows"
                    | "return"
                    | "self"
                    | "some"
                    | "static"
                    | "struct"
                    | "subscript"
                    | "super"
                    | "switch"
                    | "throw"
                    | "throws"
                    | "true"
                    | "try"
                    | "typealias"
                    | "unowned"
                    | "var"
                    | "weak"
                    | "where"
                    | "while"
            ) {
                TokenKind::Keyword
            } else if word == "Self" || is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Ruby => {
            if matches!(
                word,
                "BEGIN"
                    | "END"
                    | "alias"
                    | "and"
                    | "begin"
                    | "break"
                    | "case"
                    | "class"
                    | "def"
                    | "do"
                    | "else"
                    | "elsif"
                    | "end"
                    | "ensure"
                    | "false"
                    | "for"
                    | "if"
                    | "in"
                    | "module"
                    | "next"
                    | "nil"
                    | "not"
                    | "or"
                    | "redo"
                    | "require"
                    | "require_relative"
                    | "rescue"
                    | "retry"
                    | "return"
                    | "self"
                    | "super"
                    | "then"
                    | "true"
                    | "undef"
                    | "unless"
                    | "until"
                    | "when"
                    | "while"
                    | "yield"
            ) {
                TokenKind::Keyword
            } else if is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Hcl => {
            if matches!(
                word,
                "assert"
                    | "backend"
                    | "check"
                    | "count"
                    | "data"
                    | "depends_on"
                    | "dynamic"
                    | "false"
                    | "for"
                    | "for_each"
                    | "if"
                    | "import"
                    | "in"
                    | "lifecycle"
                    | "locals"
                    | "module"
                    | "moved"
                    | "null"
                    | "output"
                    | "provider"
                    | "required_providers"
                    | "resource"
                    | "terraform"
                    | "true"
                    | "variable"
            ) {
                TokenKind::Keyword
            } else if matches!(
                word,
                "any" | "bool" | "list" | "map" | "number" | "object" | "set" | "string" | "tuple"
            ) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Graphql => {
            if matches!(
                word,
                "directive"
                    | "enum"
                    | "extend"
                    | "false"
                    | "fragment"
                    | "implements"
                    | "input"
                    | "interface"
                    | "mutation"
                    | "null"
                    | "on"
                    | "query"
                    | "repeatable"
                    | "scalar"
                    | "schema"
                    | "subscription"
                    | "true"
                    | "type"
                    | "union"
            ) {
                TokenKind::Keyword
            } else if matches!(word, "ID" | "Int" | "Float" | "String" | "Boolean")
                || is_pascal_case(word)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Proto => {
            if matches!(
                word,
                "edition"
                    | "enum"
                    | "extend"
                    | "extensions"
                    | "false"
                    | "group"
                    | "import"
                    | "map"
                    | "max"
                    | "message"
                    | "oneof"
                    | "option"
                    | "optional"
                    | "package"
                    | "public"
                    | "repeated"
                    | "required"
                    | "reserved"
                    | "returns"
                    | "rpc"
                    | "service"
                    | "stream"
                    | "syntax"
                    | "to"
                    | "true"
                    | "weak"
            ) {
                TokenKind::Keyword
            } else if matches!(
                word,
                "bool"
                    | "bytes"
                    | "double"
                    | "fixed32"
                    | "fixed64"
                    | "float"
                    | "int32"
                    | "int64"
                    | "sfixed32"
                    | "sfixed64"
                    | "sint32"
                    | "sint64"
                    | "string"
                    | "uint32"
                    | "uint64"
            ) || is_pascal_case(word)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Nix => {
            if matches!(
                word,
                "assert"
                    | "builtins"
                    | "else"
                    | "false"
                    | "if"
                    | "import"
                    | "in"
                    | "inherit"
                    | "let"
                    | "null"
                    | "or"
                    | "rec"
                    | "then"
                    | "true"
                    | "with"
            ) {
                TokenKind::Keyword
            } else if is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::PowerShell => {
            let lower = word.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "begin"
                    | "break"
                    | "catch"
                    | "class"
                    | "continue"
                    | "data"
                    | "do"
                    | "dynamicparam"
                    | "else"
                    | "elseif"
                    | "end"
                    | "enum"
                    | "exit"
                    | "filter"
                    | "finally"
                    | "for"
                    | "foreach"
                    | "from"
                    | "function"
                    | "if"
                    | "in"
                    | "param"
                    | "process"
                    | "return"
                    | "switch"
                    | "throw"
                    | "trap"
                    | "try"
                    | "until"
                    | "using"
                    | "var"
                    | "while"
                    | "workflow"
            ) {
                TokenKind::Keyword
            } else if is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Php => {
            if matches!(
                word,
                "abstract"
                    | "and"
                    | "array"
                    | "as"
                    | "break"
                    | "callable"
                    | "case"
                    | "catch"
                    | "class"
                    | "clone"
                    | "const"
                    | "continue"
                    | "declare"
                    | "default"
                    | "do"
                    | "echo"
                    | "else"
                    | "elseif"
                    | "empty"
                    | "enddeclare"
                    | "endfor"
                    | "endforeach"
                    | "endif"
                    | "endswitch"
                    | "endwhile"
                    | "enum"
                    | "extends"
                    | "false"
                    | "final"
                    | "finally"
                    | "fn"
                    | "for"
                    | "foreach"
                    | "function"
                    | "global"
                    | "goto"
                    | "if"
                    | "implements"
                    | "include"
                    | "include_once"
                    | "instanceof"
                    | "interface"
                    | "isset"
                    | "list"
                    | "match"
                    | "namespace"
                    | "new"
                    | "null"
                    | "or"
                    | "print"
                    | "private"
                    | "protected"
                    | "public"
                    | "readonly"
                    | "require"
                    | "require_once"
                    | "return"
                    | "static"
                    | "switch"
                    | "throw"
                    | "trait"
                    | "true"
                    | "try"
                    | "unset"
                    | "use"
                    | "var"
                    | "while"
                    | "xor"
                    | "yield"
            ) {
                TokenKind::Keyword
            } else if matches!(
                word,
                "bool"
                    | "float"
                    | "int"
                    | "iterable"
                    | "mixed"
                    | "never"
                    | "object"
                    | "parent"
                    | "self"
                    | "string"
                    | "void"
            ) || is_pascal_case(word)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Lua => {
            if matches!(
                word,
                "and"
                    | "break"
                    | "do"
                    | "else"
                    | "elseif"
                    | "end"
                    | "false"
                    | "for"
                    | "function"
                    | "goto"
                    | "if"
                    | "in"
                    | "local"
                    | "nil"
                    | "not"
                    | "or"
                    | "repeat"
                    | "return"
                    | "then"
                    | "true"
                    | "until"
                    | "while"
            ) {
                TokenKind::Keyword
            } else if is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Elixir => {
            if matches!(
                word,
                "after"
                    | "and"
                    | "case"
                    | "catch"
                    | "cond"
                    | "def"
                    | "defdelegate"
                    | "defexception"
                    | "defguard"
                    | "defguardp"
                    | "defimpl"
                    | "defmacro"
                    | "defmacrop"
                    | "defmodule"
                    | "defoverridable"
                    | "defp"
                    | "defprotocol"
                    | "defstruct"
                    | "do"
                    | "else"
                    | "end"
                    | "false"
                    | "fn"
                    | "for"
                    | "if"
                    | "import"
                    | "in"
                    | "nil"
                    | "not"
                    | "or"
                    | "quote"
                    | "raise"
                    | "receive"
                    | "require"
                    | "rescue"
                    | "super"
                    | "throw"
                    | "true"
                    | "try"
                    | "unless"
                    | "unquote"
                    | "use"
                    | "when"
                    | "with"
            ) {
                TokenKind::Keyword
            } else if is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Scala => {
            if matches!(
                word,
                "abstract"
                    | "case"
                    | "catch"
                    | "class"
                    | "def"
                    | "derives"
                    | "do"
                    | "else"
                    | "end"
                    | "enum"
                    | "export"
                    | "extends"
                    | "extension"
                    | "false"
                    | "final"
                    | "finally"
                    | "for"
                    | "forSome"
                    | "given"
                    | "if"
                    | "implicit"
                    | "import"
                    | "inline"
                    | "lazy"
                    | "match"
                    | "new"
                    | "null"
                    | "object"
                    | "opaque"
                    | "open"
                    | "override"
                    | "package"
                    | "private"
                    | "protected"
                    | "return"
                    | "sealed"
                    | "super"
                    | "then"
                    | "this"
                    | "throw"
                    | "trait"
                    | "transparent"
                    | "true"
                    | "try"
                    | "type"
                    | "using"
                    | "val"
                    | "var"
                    | "while"
                    | "with"
                    | "yield"
            ) {
                TokenKind::Keyword
            } else if is_pascal_case(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Zig => {
            if matches!(
                word,
                "addrspace"
                    | "align"
                    | "allowzero"
                    | "and"
                    | "anyframe"
                    | "asm"
                    | "async"
                    | "await"
                    | "break"
                    | "callconv"
                    | "catch"
                    | "comptime"
                    | "const"
                    | "continue"
                    | "defer"
                    | "else"
                    | "enum"
                    | "errdefer"
                    | "error"
                    | "export"
                    | "extern"
                    | "false"
                    | "fn"
                    | "for"
                    | "if"
                    | "inline"
                    | "linksection"
                    | "noalias"
                    | "noinline"
                    | "nosuspend"
                    | "null"
                    | "opaque"
                    | "or"
                    | "orelse"
                    | "packed"
                    | "pub"
                    | "resume"
                    | "return"
                    | "struct"
                    | "suspend"
                    | "switch"
                    | "test"
                    | "threadlocal"
                    | "true"
                    | "try"
                    | "undefined"
                    | "union"
                    | "unreachable"
                    | "usingnamespace"
                    | "var"
                    | "volatile"
                    | "while"
            ) {
                TokenKind::Keyword
            } else if matches!(
                word,
                "anyerror"
                    | "anyopaque"
                    | "anytype"
                    | "bool"
                    | "c_char"
                    | "c_int"
                    | "c_long"
                    | "c_longdouble"
                    | "c_longlong"
                    | "c_short"
                    | "c_uint"
                    | "c_ulong"
                    | "c_ulonglong"
                    | "c_ushort"
                    | "comptime_float"
                    | "comptime_int"
                    | "f16"
                    | "f32"
                    | "f64"
                    | "f80"
                    | "f128"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "noreturn"
                    | "type"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
                    | "void"
            ) || is_pascal_case(word)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Lang::Nginx => {
            if matches!(
                word,
                "access_log"
                    | "add_header"
                    | "break"
                    | "client_max_body_size"
                    | "error_log"
                    | "error_page"
                    | "events"
                    | "fastcgi_pass"
                    | "geo"
                    | "gzip"
                    | "gzip_types"
                    | "http"
                    | "if"
                    | "include"
                    | "index"
                    | "keepalive_timeout"
                    | "limit_req"
                    | "limit_req_zone"
                    | "listen"
                    | "location"
                    | "mail"
                    | "map"
                    | "off"
                    | "on"
                    | "proxy_http_version"
                    | "proxy_pass"
                    | "proxy_redirect"
                    | "proxy_set_header"
                    | "return"
                    | "rewrite"
                    | "root"
                    | "server"
                    | "server_name"
                    | "set"
                    | "ssl_certificate"
                    | "ssl_certificate_key"
                    | "ssl_protocols"
                    | "stream"
                    | "try_files"
                    | "types"
                    | "upstream"
                    | "worker_connections"
                    | "worker_processes"
            ) {
                TokenKind::Keyword
            } else {
                TokenKind::Plain
            }
        }
        _ => TokenKind::Plain,
    }
}

fn scan_nix_indented_string(code: &str, i: usize) -> usize {
    let bytes = code.as_bytes();
    let mut j = i + 2;
    while j < bytes.len() {
        if code[j..].starts_with("''") {
            let next = bytes.get(j + 2).copied();
            if matches!(next, Some(b'\'' | b'$')) {
                j += 3;
                continue;
            }
            if next == Some(b'\\') {
                j += 3;
                if j < bytes.len() {
                    j += next_char_len(code, j);
                }
                continue;
            }
            return j + 2;
        }
        j += next_char_len(code, j);
    }
    bytes.len()
}

fn scan_make_var(code: &str, i: usize) -> usize {
    let bytes = code.as_bytes();
    if i + 1 >= bytes.len() {
        return i + 1;
    }
    let next = bytes[i + 1];
    if next == b'(' || next == b'{' {
        let close = if next == b'(' { b')' } else { b'}' };
        let mut j = i + 2;
        while j < bytes.len() && bytes[j] != close && bytes[j] != b'\n' {
            j += next_char_len(code, j);
        }
        if j < bytes.len() && bytes[j] == close {
            j += 1;
        }
        return j;
    }
    if matches!(next, b'@' | b'<' | b'^' | b'*' | b'+' | b'?') || is_ident_char(next) {
        return i + 2;
    }
    i + 1
}

fn is_pascal_case(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase() && chars.any(|c| c.is_ascii_lowercase())
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn next_char_len(s: &str, i: usize) -> usize {
    s[i..].chars().next().map_or(1, char::len_utf8)
}

fn scan_to_eol(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn scan_quoted(code: &str, mut i: usize, quote: u8) -> usize {
    let bytes = code.as_bytes();
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            i += next_char_len(code, i);
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        if bytes[i] == b'\n' && quote != b'`' {
            return i;
        }
        i += next_char_len(code, i);
    }
    i
}

fn scan_triple_quoted(code: &str, i: usize, quote: u8) -> usize {
    let bytes = code.as_bytes();
    let delim = if quote == b'"' { "\"\"\"" } else { "'''" };
    let mut j = i + 3;
    while j < bytes.len() {
        if bytes[j] == b'\\' && quote == b'"' && j + 1 < bytes.len() {
            j += 1;
            j += next_char_len(code, j);
            continue;
        }
        if code[j..].starts_with(delim) {
            return j + 3;
        }
        j += next_char_len(code, j);
    }
    bytes.len()
}

fn scan_raw_backtick(code: &str, i: usize) -> usize {
    let bytes = code.as_bytes();
    let mut j = i + 1;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            return j + 1;
        }
        j += next_char_len(code, j);
    }
    bytes.len()
}

fn scan_dollar_var(code: &str, mut i: usize) -> usize {
    let bytes = code.as_bytes();
    i += 1;
    if i < bytes.len() && bytes[i] == b'{' {
        i += 1;
        while i < bytes.len() && bytes[i] != b'}' && bytes[i] != b'\n' {
            i += next_char_len(code, i);
        }
        if i < bytes.len() && bytes[i] == b'}' {
            i += 1;
        }
    } else {
        while i < bytes.len() && is_ident_char(bytes[i]) {
            i += 1;
        }
    }
    i
}

fn scan_rust_char_or_lifetime(code: &str, i: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    if i + 1 >= bytes.len() {
        return None;
    }
    if bytes[i + 1] == b'\\' {
        // Escaped char literal like `'\''`, `'\\'`, `'\n'`, or `'\u{1234}'`.
        let mut j = i + 2;
        if j < bytes.len() && bytes[j] != b'\n' {
            // Always consume the first escaped character (so `'\''` doesn't terminate early).
            j += next_char_len(code, j);
        }
        while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' {
            j += next_char_len(code, j);
        }
        if j < bytes.len() && bytes[j] == b'\'' {
            return Some(j + 1);
        }
        return None;
    }
    let ch_len = next_char_len(code, i + 1);
    if i + 1 + ch_len < bytes.len() && bytes[i + 1 + ch_len] == b'\'' {
        return Some(i + 1 + ch_len + 1);
    }
    if bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_' {
        let mut j = i + 1;
        while j < bytes.len() && is_ident_char(bytes[j]) {
            j += 1;
        }
        return Some(j);
    }
    None
}

fn scan_number(bytes: &[u8], mut i: usize) -> usize {
    if i + 1 < bytes.len()
        && bytes[i] == b'0'
        && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
    {
        i += 2;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    // Scientific notation exponent: e.g. `1e10`, `1.5e-3`, `2E+5`.
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let mut exp = i + 1;
        if exp < bytes.len() && matches!(bytes[exp], b'+' | b'-') {
            exp += 1;
        }
        if exp < bytes.len() && bytes[exp].is_ascii_digit() {
            i = exp + 1;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
        }
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_covers(lang: Lang, code: &str) -> Vec<(usize, TokenKind)> {
        let spans = highlight(lang, code);
        let mut at = 0;
        for &(len, _) in &spans {
            assert!(len > 0, "spans must be non-empty");
            assert!(
                code.is_char_boundary(at + len),
                "spans must stay on UTF-8 boundaries"
            );
            at += len;
        }
        assert_eq!(at, code.len(), "spans must cover the entire input");
        spans
    }

    #[test]
    fn detects_languages_from_hints_filenames_and_content() {
        assert_eq!(
            Lang::detect(
                Some("text"),
                Some("Chalk_Custom.terminal"),
                "<?xml version=\"1.0\"?>\n<plist><dict></dict></plist>"
            ),
            Lang::Xml
        );
        assert_eq!(
            Lang::detect(Some("Plain Text"), None, "<?xml version=\"1.0\"?>"),
            Lang::Xml
        );
        assert_eq!(Lang::detect(Some("rust"), None, ""), Lang::Rust);
        assert_eq!(Lang::detect(Some("ts"), None, ""), Lang::Js);
        assert_eq!(Lang::detect(Some("c#"), None, ""), Lang::CSharp);
        assert_eq!(Lang::detect(Some("golang"), None, ""), Lang::Go);
        assert_eq!(Lang::detect(Some("c++"), None, ""), Lang::Cpp);
        assert_eq!(Lang::detect(Some("java"), None, ""), Lang::Java);
        assert_eq!(Lang::detect(Some("kotlin"), None, ""), Lang::Kotlin);
        assert_eq!(Lang::detect(Some("swift"), None, ""), Lang::Swift);
        assert_eq!(Lang::detect(Some("ruby"), None, ""), Lang::Ruby);
        assert_eq!(Lang::detect(Some("yml"), None, ""), Lang::Yaml);
        assert_eq!(Lang::detect(Some("toml"), None, ""), Lang::Toml);
        assert_eq!(Lang::detect(Some("scss"), None, ""), Lang::Css);
        assert_eq!(Lang::detect(Some("markdown"), None, ""), Lang::Markdown);
        assert_eq!(Lang::detect(Some("dockerfile"), None, ""), Lang::Docker);
        assert_eq!(Lang::detect(Some("terraform"), None, ""), Lang::Hcl);
        assert_eq!(Lang::detect(Some("gql"), None, ""), Lang::Graphql);
        assert_eq!(Lang::detect(Some("log"), None, ""), Lang::Log);
        assert_eq!(Lang::detect(Some("dotenv"), None, ""), Lang::Ini);
        assert_eq!(Lang::detect(Some("protobuf"), None, ""), Lang::Proto);
        assert_eq!(Lang::detect(Some("http"), None, ""), Lang::Http);
        assert_eq!(Lang::detect(Some("justfile"), None, ""), Lang::Makefile);
        assert_eq!(Lang::detect(Some("nix"), None, ""), Lang::Nix);
        assert_eq!(Lang::detect(Some("pwsh"), None, ""), Lang::PowerShell);
        assert_eq!(Lang::detect(Some("php"), None, ""), Lang::Php);
        assert_eq!(Lang::detect(Some("lua"), None, ""), Lang::Lua);
        assert_eq!(Lang::detect(Some("elixir"), None, ""), Lang::Elixir);
        assert_eq!(Lang::detect(Some("scala"), None, ""), Lang::Scala);
        assert_eq!(Lang::detect(Some("zig"), None, ""), Lang::Zig);
        assert_eq!(Lang::detect(Some("nginx"), None, ""), Lang::Nginx);

        // Filename detection including extensionless & multi-part names.
        assert_eq!(Lang::detect(None, Some("deploy.sh"), ""), Lang::Shell);
        assert_eq!(Lang::detect(None, Some("Program.cs"), ""), Lang::CSharp);
        assert_eq!(Lang::detect(None, Some("main.go"), ""), Lang::Go);
        assert_eq!(Lang::detect(None, Some("engine.hpp"), ""), Lang::Cpp);
        assert_eq!(Lang::detect(None, Some("App.java"), ""), Lang::Java);
        assert_eq!(Lang::detect(None, Some("Main.kt"), ""), Lang::Kotlin);
        assert_eq!(Lang::detect(None, Some("View.swift"), ""), Lang::Swift);
        assert_eq!(Lang::detect(None, Some("Gemfile"), ""), Lang::Ruby);
        assert_eq!(Lang::detect(None, Some("ci/deploy.yaml"), ""), Lang::Yaml);
        assert_eq!(Lang::detect(None, Some("Cargo.toml"), ""), Lang::Toml);
        assert_eq!(Lang::detect(None, Some("styles.css"), ""), Lang::Css);
        assert_eq!(Lang::detect(None, Some("README.md"), ""), Lang::Markdown);
        assert_eq!(Lang::detect(None, Some("Dockerfile"), ""), Lang::Docker);
        assert_eq!(
            Lang::detect(None, Some("docker/Dockerfile.prod"), ""),
            Lang::Docker
        );
        assert_eq!(Lang::detect(None, Some("app.dockerfile"), ""), Lang::Docker);
        assert_eq!(Lang::detect(None, Some("infra/main.tf"), ""), Lang::Hcl);
        assert_eq!(
            Lang::detect(None, Some("schema.graphql"), ""),
            Lang::Graphql
        );
        assert_eq!(Lang::detect(None, Some("server.log"), ""), Lang::Log);
        assert_eq!(Lang::detect(None, Some(".env.local"), ""), Lang::Ini);
        assert_eq!(Lang::detect(None, Some(".editorconfig"), ""), Lang::Ini);
        assert_eq!(Lang::detect(None, Some("order.proto"), ""), Lang::Proto);
        assert_eq!(Lang::detect(None, Some("api.http"), ""), Lang::Http);
        assert_eq!(Lang::detect(None, Some("Makefile"), ""), Lang::Makefile);
        assert_eq!(Lang::detect(None, Some("Justfile"), ""), Lang::Makefile);
        assert_eq!(Lang::detect(None, Some("flake.nix"), ""), Lang::Nix);
        assert_eq!(Lang::detect(None, Some("deploy.ps1"), ""), Lang::PowerShell);
        assert_eq!(Lang::detect(None, Some("index.php"), ""), Lang::Php);
        assert_eq!(Lang::detect(None, Some("init.lua"), ""), Lang::Lua);
        assert_eq!(Lang::detect(None, Some("router.ex"), ""), Lang::Elixir);
        assert_eq!(Lang::detect(None, Some("Main.scala"), ""), Lang::Scala);
        assert_eq!(Lang::detect(None, Some("build.zig"), ""), Lang::Zig);
        assert_eq!(
            Lang::detect(None, Some("/etc/nginx/nginx.conf"), ""),
            Lang::Nginx
        );

        // Content sniffing.
        assert_eq!(Lang::detect(None, None, "{\n  \"ok\": true\n}"), Lang::Json);
        assert_eq!(
            Lang::detect(None, None, "SELECT id FROM users WHERE active = true;"),
            Lang::Sql
        );
        assert_eq!(
            Lang::detect(None, None, "diff --git a/foo b/foo\n@@ -1 +1 @@\n+hi"),
            Lang::Diff
        );
        assert_eq!(
            Lang::detect(None, None, "using System;\npublic record Order(int Id);\n"),
            Lang::CSharp
        );
        assert_eq!(
            Lang::detect(None, None, "package main\nimport \"fmt\"\nfunc main() {}"),
            Lang::Go
        );
        assert_eq!(
            Lang::detect(
                None,
                None,
                "package com.example;\nimport java.util.List;\npublic class App {}"
            ),
            Lang::Java
        );
        assert_eq!(
            Lang::detect(None, None, "#include <vector>\nint main() { return 0; }"),
            Lang::Cpp
        );
        assert_eq!(
            Lang::detect(None, None, "data class User(val id: Int)\nfun greet() {}"),
            Lang::Kotlin
        );
        assert_eq!(
            Lang::detect(None, None, "import SwiftUI\nstruct ContentView: View {}"),
            Lang::Swift
        );
        assert_eq!(
            Lang::detect(None, None, "def greet(name)\n  puts name\nend"),
            Lang::Ruby
        );
        assert_eq!(
            Lang::detect(None, None, "[package]\nname = \"slackless\"\n"),
            Lang::Toml
        );
        assert_eq!(
            Lang::detect(
                None,
                None,
                "FROM rust:1.80-slim AS builder\nWORKDIR /app\nCOPY . .\nRUN cargo build"
            ),
            Lang::Docker
        );
        assert_eq!(
            Lang::detect(
                None,
                None,
                "query GetUser($id: ID!) {\n  user(id: $id) { name }\n}"
            ),
            Lang::Graphql
        );
        assert_eq!(Lang::detect(None, None, "<?php\necho $name;\n"), Lang::Php);
        assert_eq!(
            Lang::detect(
                None,
                None,
                "const std = @import(\"std\");\npub fn main() !void {}"
            ),
            Lang::Zig
        );
        assert_eq!(
            Lang::detect(None, None, "defmodule App do\n  def run, do: :ok\nend"),
            Lang::Elixir
        );
        assert_eq!(
            Lang::detect(None, None, "case class Order(id: Int)\n"),
            Lang::Scala
        );
        assert_eq!(
            Lang::detect(
                None,
                None,
                "syntax = \"proto3\";\nmessage User { string id = 1; }"
            ),
            Lang::Proto
        );
        assert_eq!(
            Lang::detect(
                None,
                None,
                "GET /v1/orders HTTP/1.1\nAuthorization: Bearer tok\n"
            ),
            Lang::Http
        );
        assert_eq!(
            Lang::detect(
                None,
                None,
                "HTTP/1.1 200 OK\nContent-Type: application/json\n"
            ),
            Lang::Http
        );
        assert_eq!(
            Lang::detect(None, None, ".PHONY: test\ntest:\n\tcargo test\n"),
            Lang::Makefile
        );
        assert_eq!(
            Lang::detect(
                None,
                None,
                "server {\n  listen 443 ssl;\n  proxy_pass http://app;\n}"
            ),
            Lang::Nginx
        );
        assert_eq!(
            Lang::detect(
                None,
                None,
                "{ pkgs ? import <nixpkgs> {} }:\nlet x = 1; in x"
            ),
            Lang::Nix
        );
        assert_eq!(
            Lang::detect(
                None,
                None,
                "2026-11-28T14:08:36Z ERROR request failed status=500"
            ),
            Lang::Log
        );
    }

    #[test]
    fn highlights_all_languages_and_utf8_safely() {
        let samples = [
            (
                Lang::Xml,
                "<!-- café -->\n<?xml version=\"1.0\"?>\n<key>ANSIBlackColor</key>",
            ),
            (
                Lang::Json,
                "// café\n{\"name\": \"日本語\", \"count\": 42, \"ok\": true}",
            ),
            (
                Lang::Rust,
                "pub fn greet<'a>(name: &'a str) -> String {\n    // héllo\n    let n = 0x2A;\n    format!(\"hi {name}\")\n}",
            ),
            (Lang::Js, "const fn = (x: MyType) => `hi ${x}` // ok"),
            (
                Lang::Python,
                "@cache\n# note\ndef fib(n):\n    \"\"\"doc\"\"\"\n    return None if n == 0 else n",
            ),
            (
                Lang::Shell,
                "export FOO=\"bar\" # set\ncargo test --workspace $FOO",
            ),
            (
                Lang::Sql,
                "-- query\nSELECT id FROM items WHERE count >= 10;",
            ),
            (Lang::Diff, "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new"),
            (
                Lang::CSharp,
                "using System;\n// café\npublic record Order(int Id, string Name);",
            ),
            (
                Lang::Go,
                "package main\n// café\nfunc main() { s := `raw\\path\\`; _ = s }",
            ),
            (
                Lang::Cpp,
                "#include <iostream>\n// café\nint main() { constexpr size_t n = 42; return 0; }",
            ),
            (
                Lang::Java,
                "@Override\npublic class App { int count = 3; String s = \"café\"; }",
            ),
            (
                Lang::Kotlin,
                "@JvmStatic\ndata class User(val id: Int, val name: String = \"café\")",
            ),
            (
                Lang::Swift,
                "@MainActor\nstruct Card { let title: String = \"café\"; var count = 1 }",
            ),
            (
                Lang::Ruby,
                "# café\ndef fetch(status: :ok)\n  User::Admin.find(1)\nend",
            ),
            (
                Lang::Yaml,
                "---\n# café\nname: \"slackless\"\nretries: 3\nenabled: true\ndefaults: &def\n  - item: *def",
            ),
            (
                Lang::Toml,
                "# café\n[package]\nname = \"slackless\"\nversion = \"1.0\"\nedition = 2024\npublish = false",
            ),
            (
                Lang::Css,
                "/* café */\n@media (min-width: 640px) {\n  .btn { --accent: #ff00aa; padding: 1.5rem !important; }\n}",
            ),
            (
                Lang::Markdown,
                "# Heading café\n> quote\n- item with `code` and [link](https://example.com) **bold**\n```rs\nfn main() {}\n```\n---",
            ),
            (
                Lang::Docker,
                "# café\nFROM rust:1.80 AS builder\nCOPY --from=builder /app/bin \"$HOME\"\nEXPOSE 8080",
            ),
            (
                Lang::Hcl,
                "# café\nresource \"aws_s3_bucket\" \"logs\" {\n  count = 1\n  force_destroy = true\n}",
            ),
            (
                Lang::Graphql,
                "# café\nquery GetUser($id: ID!) @cached {\n  user(id: $id) { name }\n}",
            ),
            (
                Lang::Log,
                "2026-11-28T14:08:36.123Z ERROR failed café status=502 latency=42ms",
            ),
            (
                Lang::Ini,
                "# café\n[database]\nexport HOST=localhost\nPORT=5432\nDEBUG=true",
            ),
            (
                Lang::Proto,
                "// café\nsyntax = \"proto3\";\nmessage Order { repeated string items = 1; int64 total = 2; }",
            ),
            (
                Lang::Http,
                "POST /v1/café HTTP/1.1\nContent-Type: application/json\n\n{\"ok\": true}",
            ),
            (
                Lang::Makefile,
                ".PHONY: build\n# café\nAPP := slackless\nbuild:\n\tcargo build --release $(APP)",
            ),
            (
                Lang::Nix,
                "# café\nlet msg = ''hello '''café'''; in { inherit msg; ok = true; }",
            ),
            (
                Lang::PowerShell,
                "<# café #>\nfunction Invoke-Sync { param($Path) Get-ChildItem -Recurse $Path }",
            ),
            (
                Lang::Php,
                "<?php\n// café\nclass Order { public function total(int $n): int { return $n; } }\n?>",
            ),
            (
                Lang::Lua,
                "--[[ café ]]\nlocal function add(a, b)\n  return a + b\nend",
            ),
            (
                Lang::Elixir,
                "# café\ndefmodule App do\n  @vsn 1\n  def ok, do: {:ok, \"café\"}\nend",
            ),
            (
                Lang::Scala,
                "@deprecated\ncase class Order(id: Int, note: String = \"café\")",
            ),
            (
                Lang::Zig,
                "// café\nconst std = @import(\"std\");\npub fn add(a: u32, b: u32) u32 { return a + b; }",
            ),
            (
                Lang::Nginx,
                "# café\nserver {\n  listen 443;\n  proxy_pass http://$upstream;\n}",
            ),
            (Lang::Plain, "plain café text"),
        ];
        for (lang, code) in samples {
            let spans = assert_covers(lang, code);
            if lang != Lang::Plain {
                assert!(
                    spans.iter().any(|&(_, k)| k != TokenKind::Plain),
                    "expected non-plain tokens for {lang:?}"
                );
            }
        }
    }

    #[test]
    fn detection_and_tokenizers_handle_esm_shebangs_escaped_chars_diffs_and_scientific_numbers() {
        // ESM/TS `export const` must detect as JS, not Shell.
        assert_eq!(
            Lang::detect(None, None, "export const greet = (x: string) => x;\n"),
            Lang::Js
        );
        assert_eq!(
            Lang::detect(None, None, "#!/usr/bin/env node\nconsole.log(1);"),
            Lang::Js
        );
        assert_eq!(
            Lang::detect(None, None, "#!/usr/local/share/bin/ruby\nputs 1"),
            Lang::Ruby
        );
        assert_eq!(
            Lang::detect(None, None, "#!/usr/bin/env lua\nprint(1)"),
            Lang::Lua
        );
        assert_eq!(
            Lang::detect(None, None, "#!/usr/bin/env pwsh\nWrite-Host 1"),
            Lang::PowerShell
        );
        // Path containing "share" must NOT falsely match "sh".
        assert_eq!(
            Lang::detect(None, None, "#!/usr/local/share/bin/awk\n{print $1}"),
            Lang::Plain
        );

        // Rust escaped quote char literal `'\''` must tokenize as a single 4-byte String span.
        let spans = assert_covers(Lang::Rust, "let q = '\\'';");
        assert!(
            spans
                .iter()
                .any(|&(len, k)| k == TokenKind::String && len == 4),
            "escaped quote literal must be 4 bytes: {spans:?}"
        );

        // Go raw backtick string with trailing backslash must close at the backtick.
        let go_spans = assert_covers(Lang::Go, "s := `C:\\dir\\` + \"ok\"");
        let go_strings: Vec<usize> = go_spans
            .iter()
            .filter_map(|&(len, k)| (k == TokenKind::String).then_some(len))
            .collect();
        assert_eq!(go_strings, vec![9, 4]);

        // Diff `---verbose` and `+++i` stay DiffDel / DiffAdd, while `--- a/f` is Keyword.
        let diff = "--- a/f\n+++ b/f\n---verbose\n+++i\n";
        let dsp = assert_covers(Lang::Diff, diff);
        assert_eq!(
            dsp,
            vec![
                (16, TokenKind::Keyword), // "--- a/f\n+++ b/f\n"
                (11, TokenKind::DiffDel), // "---verbose\n"
                (5, TokenKind::DiffAdd),  // "+++i\n"
            ]
        );

        // Scientific notation stays one single Number token.
        let num_spans = assert_covers(Lang::Json, r#"{"a": 1.5e-3, "b": 2E+5}"#);
        let nums: Vec<usize> = num_spans
            .iter()
            .filter_map(|&(len, k)| (k == TokenKind::Number).then_some(len))
            .collect();
        assert_eq!(nums, vec![6, 4]);

        // Adversarial boundary sweep across every Lang with lone openers & multi-byte UTF-8.
        for lang in [
            Lang::Plain,
            Lang::Rust,
            Lang::Js,
            Lang::Python,
            Lang::Shell,
            Lang::Sql,
            Lang::Json,
            Lang::Xml,
            Lang::Diff,
            Lang::CSharp,
            Lang::Go,
            Lang::Cpp,
            Lang::Java,
            Lang::Kotlin,
            Lang::Swift,
            Lang::Ruby,
            Lang::Yaml,
            Lang::Toml,
            Lang::Css,
            Lang::Markdown,
            Lang::Docker,
            Lang::Hcl,
            Lang::Graphql,
            Lang::Log,
            Lang::Ini,
            Lang::Proto,
            Lang::Http,
            Lang::Makefile,
            Lang::Nix,
            Lang::PowerShell,
            Lang::Php,
            Lang::Lua,
            Lang::Elixir,
            Lang::Scala,
            Lang::Zig,
            Lang::Nginx,
        ] {
            for hostile in [
                "",
                "'",
                "'\\",
                "''\\é",
                "\"",
                "\"\"\"é",
                "`é",
                "<",
                "<#é",
                "<!--",
                "$é",
                "$(é",
                "\\é",
                "/*",
                "--[[é",
                "1e+",
                "@é",
                "#é",
                ":é",
                "[é",
                "[[é",
                "--é",
                "!imp",
                "**é",
                "[a](é",
                "---é",
                "&é",
                "*é",
                "HTTP/",
                "GET ",
                "2026-11-28T",
            ] {
                let _ = assert_covers(lang, hostile);
            }
        }
    }

    #[test]
    fn dedicated_tokenizers_classify_language_constructs() {
        fn slices(lang: Lang, code: &str) -> Vec<(&str, TokenKind)> {
            let spans = assert_covers(lang, code);
            let mut at = 0;
            spans
                .into_iter()
                .map(|(len, kind)| {
                    let s = &code[at..at + len];
                    at += len;
                    (s, kind)
                })
                .collect()
        }

        let jsonc = slices(Lang::Json, "// note\n/* blk */ {\"ok\": true}");
        assert!(jsonc.contains(&("// note", TokenKind::Comment)));
        assert!(jsonc.contains(&("/* blk */", TokenKind::Comment)));
        assert!(jsonc.contains(&("\"ok\"", TokenKind::Attr)));

        let yaml = slices(Lang::Yaml, "name: \"app\"\nenabled: true\nref: *base\n");
        assert!(yaml.contains(&("name", TokenKind::Attr)));
        assert!(yaml.contains(&("\"app\"", TokenKind::String)));
        assert!(yaml.contains(&("true", TokenKind::Keyword)));
        assert!(yaml.contains(&("*base", TokenKind::Type)));

        let toml = slices(
            Lang::Toml,
            "[package]\nname = \"app\"\ndesc = \"\"\"a\nb\"\"\"\n",
        );
        assert!(toml.contains(&("package", TokenKind::Tag)));
        assert!(toml.contains(&("name", TokenKind::Attr)));
        assert!(toml.contains(&("\"\"\"a\nb\"\"\"", TokenKind::String)));

        let css = slices(
            Lang::Css,
            "@media screen {\n  .btn { --bg: #ff00aa; margin: 2rem !important; }\n}",
        );
        assert!(css.contains(&("@media", TokenKind::Keyword)));
        assert!(css.contains(&(".btn", TokenKind::Tag)));
        assert!(css.contains(&("--bg", TokenKind::Attr)));
        assert!(css.contains(&("#ff00aa", TokenKind::Number)));
        assert!(css.contains(&("2rem", TokenKind::Number)));
        assert!(css.contains(&("!important", TokenKind::Keyword)));

        let md = slices(
            Lang::Markdown,
            "# Title\n- [docs](https://a.test) `ok`\n```\ncode\n```\n",
        );
        assert!(md.contains(&("# Title", TokenKind::Tag)));
        assert!(md.contains(&("docs", TokenKind::Attr)));
        assert!(md.contains(&("https://a.test", TokenKind::String)));
        assert!(md.contains(&("`ok`", TokenKind::String)));
        assert!(md.contains(&("code", TokenKind::String)));

        let docker = slices(
            Lang::Docker,
            "FROM rust:1.80 AS builder\nCOPY --from=builder $SRC /app\n",
        );
        assert!(docker.contains(&("FROM", TokenKind::Keyword)));
        assert!(docker.contains(&("AS", TokenKind::Keyword)));
        assert!(docker.contains(&("COPY", TokenKind::Keyword)));
        assert!(docker.contains(&("--from", TokenKind::Type)));
        assert!(docker.contains(&("$SRC", TokenKind::Attr)));

        let log = slices(
            Lang::Log,
            "2026-11-28T14:08:36Z ERROR WARN INFO status=500\n",
        );
        assert!(log.contains(&("2026-11-28T14:08:36Z", TokenKind::Comment)));
        assert!(log.contains(&("ERROR", TokenKind::DiffDel)));
        assert!(log.contains(&("WARN", TokenKind::Tag)));
        assert!(log.contains(&("INFO", TokenKind::DiffAdd)));
        assert!(log.contains(&("status", TokenKind::Attr)));
        assert!(log.contains(&("500", TokenKind::Number)));

        let ini = slices(Lang::Ini, "[core]\nexport DEBUG=true\nPORT=8080\n");
        assert!(ini.contains(&("core", TokenKind::Tag)));
        assert!(ini.contains(&("export", TokenKind::Keyword)));
        assert!(ini.contains(&("DEBUG", TokenKind::Attr)));
        assert!(ini.contains(&("true", TokenKind::Keyword)));
        assert!(ini.contains(&("8080", TokenKind::Number)));

        let http = slices(
            Lang::Http,
            "GET /v1/items HTTP/1.1\nAccept: application/json\n\n{\"ok\": true}\n###\nHTTP/1.1 404 Not Found\n",
        );
        assert!(http.contains(&("GET", TokenKind::Keyword)));
        assert!(http.contains(&("/v1/items", TokenKind::String)));
        assert!(http.contains(&("HTTP/1.1", TokenKind::Type)));
        assert!(http.contains(&("Accept", TokenKind::Attr)));
        assert!(http.contains(&("\"ok\"", TokenKind::Attr)));
        assert!(http.contains(&("404", TokenKind::DiffDel)));

        let make = slices(Lang::Makefile, "APP := foo\nbuild: deps\n\t$(APP) --ok\n");
        assert!(make.contains(&("APP", TokenKind::Attr)));
        assert!(make.contains(&("build", TokenKind::Tag)));
        assert!(make.contains(&("$(APP)", TokenKind::Attr)));
        assert!(make.contains(&("--ok", TokenKind::Type)));

        // Ruby: `:ok` is a symbol (`Attr`), whereas `Foo::Bar` keeps `Bar` as a `Type`.
        let ruby = slices(Lang::Ruby, "Foo::Bar.call(:ok)");
        assert!(ruby.contains(&("Bar", TokenKind::Type)));
        assert!(ruby.contains(&(":ok", TokenKind::Attr)));

        let cpp = slices(Lang::Cpp, "#include <vector>\nconstexpr uint32_t x = 1;");
        assert!(cpp.contains(&("#include", TokenKind::Keyword)));
        assert!(cpp.contains(&("constexpr", TokenKind::Keyword)));
        assert!(cpp.contains(&("uint32_t", TokenKind::Type)));

        let gql = slices(Lang::Graphql, "query Q($id: ID!) @live { u(id: $id) }");
        assert!(gql.contains(&("query", TokenKind::Keyword)));
        assert!(gql.contains(&("$id", TokenKind::Attr)));
        assert!(gql.contains(&("ID", TokenKind::Type)));
        assert!(gql.contains(&("@live", TokenKind::Attr)));

        let php = slices(Lang::Php, "<?php echo $msg; ?>");
        assert!(php.contains(&("<?php", TokenKind::Tag)));
        assert!(php.contains(&("echo", TokenKind::Keyword)));
        assert!(php.contains(&("$msg", TokenKind::Attr)));
        assert!(php.contains(&("?>", TokenKind::Tag)));

        let zig = slices(
            Lang::Zig,
            "const std = @import(\"std\"); comptime x: u32 = 1;",
        );
        assert!(zig.contains(&("@import", TokenKind::Attr)));
        assert!(zig.contains(&("comptime", TokenKind::Keyword)));
        assert!(zig.contains(&("u32", TokenKind::Type)));

        let nix = slices(Lang::Nix, "let s = ''a ''' b''; in s");
        assert!(nix.contains(&("let", TokenKind::Keyword)));
        assert!(nix.contains(&("''a ''' b''", TokenKind::String)));
        assert!(nix.contains(&("in", TokenKind::Keyword)));
    }

    #[test]
    fn lang_detect_and_highlight_handle_multibyte_utf8_and_non_greedy_markdown_links() {
        // Previously panicked slicing `first_code_line[..5]` mid-UTF-8 char.
        for sample in [
            "testå\nRUN echo hi",
            "abcdé\nCOPY . /app",
            "ab🚀c\nWORKDIR /app",
            "日本語テスト",
            "# comment\nüber",
        ] {
            let _ = Lang::detect(None, None, sample);
            let _ = Lang::from_content(sample);
        }
        assert_eq!(
            Lang::from_content("FROM rust:1.85\nRUN cargo build"),
            Lang::Docker
        );

        // `[INFO]` before `[docs](https://example.com)` must not swallow intermediate text.
        let sample_md = "[INFO] See [docs](https://example.com)!";
        let mut at = 0;
        let md: Vec<(&str, TokenKind)> = highlight(Lang::Markdown, sample_md)
            .into_iter()
            .map(|(len, kind)| {
                let s = &sample_md[at..at + len];
                at += len;
                (s, kind)
            })
            .collect();
        assert!(md.contains(&("docs", TokenKind::Attr)), "{md:?}");
        assert!(
            md.contains(&("https://example.com", TokenKind::String)),
            "{md:?}"
        );
        assert!(
            md.contains(&("[INFO] See [", TokenKind::Plain)),
            "prefix should stay plain: {md:?}"
        );

        // Token-span sum & char-boundary invariant across every supported language on tricky UTF-8 inputs.
        let tricky =
            "héllo \"unterminated 🚀\n'single\n// 日本語\n# café\n/* unclosed\n[a] [b](c) `tick\n";
        for lang in [
            Lang::Xml,
            Lang::Json,
            Lang::Rust,
            Lang::Js,
            Lang::Python,
            Lang::Shell,
            Lang::Sql,
            Lang::Diff,
            Lang::CSharp,
            Lang::Go,
            Lang::Cpp,
            Lang::Java,
            Lang::Kotlin,
            Lang::Swift,
            Lang::Ruby,
            Lang::Yaml,
            Lang::Toml,
            Lang::Css,
            Lang::Markdown,
            Lang::Docker,
            Lang::Hcl,
            Lang::Graphql,
            Lang::Log,
            Lang::Ini,
            Lang::Proto,
            Lang::Http,
            Lang::Makefile,
            Lang::Nix,
            Lang::PowerShell,
            Lang::Php,
            Lang::Lua,
            Lang::Elixir,
            Lang::Scala,
            Lang::Zig,
            Lang::Nginx,
            Lang::Plain,
        ] {
            let spans = highlight(lang, tricky);
            let mut pos = 0usize;
            for (len, _) in spans {
                pos += len;
                assert!(
                    tricky.is_char_boundary(pos),
                    "lang {lang:?} produced non-char-boundary offset {pos}"
                );
            }
            assert_eq!(
                pos,
                tricky.len(),
                "lang {lang:?} did not cover entire input"
            );
        }
    }

    #[test]
    fn highlight_covers_css_vars_log_timestamps_nix_escapes_and_shell_make_vars() {
        let has_token = |lang: Lang, code: &str, needle: &str, expected: TokenKind| {
            let mut offset = 0usize;
            for (len, kind) in highlight(lang, code) {
                if &code[offset..offset + len] == needle && kind == expected {
                    return true;
                }
                offset += len;
            }
            false
        };

        // CSS: Sass `$var`, custom property `--prop`, hex color inside `{ }`, `#id` selector.
        let css = "#hero { color: #ff8800; --brand-fg: $accent-1; }";
        assert!(has_token(Lang::Css, css, "#hero", TokenKind::Type));
        assert!(has_token(Lang::Css, css, "#ff8800", TokenKind::Number));
        assert!(has_token(Lang::Css, css, "--brand-fg", TokenKind::Attr));
        assert!(has_token(Lang::Css, css, "$accent-1", TokenKind::Attr));

        let log = "2026-12-15T10:30:00.123+01:00 INFO ok\n10:30:01,456 WARN retry";
        assert!(has_token(
            Lang::Log,
            log,
            "2026-12-15T10:30:00.123+01:00",
            TokenKind::Comment
        ));
        assert!(has_token(
            Lang::Log,
            log,
            "10:30:01,456",
            TokenKind::Comment
        ));

        // Nix: indented string with `'''`, `''$`, and `''\n` escapes.
        let nix = "let s = ''line ''' ''$ ''\\n end''; in s";
        assert!(has_token(
            Lang::Nix,
            nix,
            "''line ''' ''$ ''\\n end''",
            TokenKind::String
        ));

        // Shell: braced `${VAR}` variable expansion.
        let sh = "echo ${BUILD_TARGET} $HOME";
        assert!(has_token(
            Lang::Shell,
            sh,
            "${BUILD_TARGET}",
            TokenKind::Attr
        ));

        // Makefile: `$(VAR)`, `${VAR}`, and automatic `$@`.
        let mk = "all:\n\techo $(CC) ${FLAGS} $@";
        assert!(has_token(Lang::Makefile, mk, "$(CC)", TokenKind::Attr));
        assert!(has_token(Lang::Makefile, mk, "${FLAGS}", TokenKind::Attr));
        assert!(has_token(Lang::Makefile, mk, "$@", TokenKind::Attr));
    }
}
