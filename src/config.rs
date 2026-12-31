//! Extracts what umbriel-resume needs from Umbriel's TOML configuration:
//! `[general] autostart` commands (excluded from the session), declared named
//! workspaces and scratchpads, and the layout gap (used to turn recorded window
//! sizes back into extent fractions).
//!
//! This is a deliberately small, line-assembling TOML scanner rather than a
//! full TOML parser: it handles comments, quoted strings, arrays across lines,
//! dotted keys, `[[workspace]]` / `[[scratchpad]]` array tables, and follows
//! `[include]` / `[include.optional]` file lists, which is all this tool needs.

use crate::util;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Guards against `include` loops.
const MAX_INCLUDE_DEPTH: usize = 8;

/// What the session config contributes to save/restore.
#[derive(Debug, Clone)]
pub struct Summary {
    /// Lowercased program names started by `general.autostart`.
    pub spawn_names: HashSet<String>,
    /// Names declared by `[[workspace]] name = ...` or an output's
    /// `workspaces = [...]` list.
    pub workspaces: HashSet<String>,
    /// Names declared by `[[scratchpad]] name = ...`.
    pub scratchpads: HashSet<String>,
    /// Global `layout.gap` in logical pixels (default 8).
    pub gap: i32,
}

impl Default for Summary {
    fn default() -> Self {
        Self {
            spawn_names: HashSet::new(),
            workspaces: HashSet::new(),
            scratchpads: HashSet::new(),
            gap: 8,
        }
    }
}

/// Load the configuration summary for this session.
pub fn load() -> Summary {
    let mut summary = Summary::default();
    if let Some(path) = config_path() {
        let mut visited = HashSet::new();
        scan_file(&path, &mut summary, &mut visited, 0);
    }
    summary
}

/// The config file Umbriel loads for this session, following the documented
/// search order, plus a private `UMBRIEL_RESUME_CONFIG` override for tests.
pub fn config_path() -> Option<PathBuf> {
    for var in ["UMBRIEL_RESUME_CONFIG", "UMBRIEL_CONFIG"] {
        if let Ok(p) = std::env::var(var) {
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
    }
    let user_base = match std::env::var("XDG_CONFIG_HOME") {
        Ok(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => util::home_dir().map(|h| h.join(".config")),
    };
    if let Some(base) = user_base {
        let path = base.join("umbriel").join("config.toml");
        if path.is_file() {
            return Some(path);
        }
    }
    let dirs = std::env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/etc/xdg".to_string());
    for dir in dirs.split(':') {
        if dir.is_empty() {
            continue;
        }
        let path = PathBuf::from(dir).join("umbriel").join("config.toml");
        if path.is_file() {
            return Some(path);
        }
    }
    for var in ["UMBRIEL_DESKTOP_CONFIG", "UMBRIEL_DEFAULT_CONFIG"] {
        if let Ok(p) = std::env::var(var) {
            if !p.is_empty() && Path::new(&p).is_file() {
                return Some(PathBuf::from(p));
            }
        }
    }
    None
}

fn scan_file(path: &Path, summary: &mut Summary, visited: &mut HashSet<PathBuf>, depth: usize) {
    if depth > MAX_INCLUDE_DEPTH {
        return;
    }
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(key) {
        return; // include cycle or duplicate include
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    scan_text(&text, &dir, summary, visited, depth);
}

#[derive(Debug)]
struct Statement {
    section: String,
    array_table: bool,
    key: String,
    value: String,
}

/// Scan one config file: includes are applied in list order, then this file's
/// own values (the including file is applied last, matching Umbriel's merge
/// rules for scalar/array replacement).
pub(crate) fn scan_text(
    text: &str,
    dir: &Path,
    summary: &mut Summary,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) {
    let statements = parse_statements(text);

    let mut required = Vec::new();
    let mut optional = Vec::new();
    for st in &statements {
        if st.key != "files" {
            continue;
        }
        if st.section == "include" {
            required.extend(parse_string_array(&st.value).unwrap_or_default());
        } else if st.section == "include.optional" {
            optional.extend(parse_string_array(&st.value).unwrap_or_default());
        }
    }
    for file in required.iter().chain(optional.iter()) {
        let optional_file = optional.contains(file) && !required.contains(file);
        if let Some(target) = resolve_include(file, dir) {
            scan_file(&target, summary, visited, depth + 1);
        } else if !optional_file && !file.is_empty() {
            // A missing required include is not an error for exclusions; the
            // compositor rejects the whole file and keeps its previous config.
        }
    }

    for st in &statements {
        apply_statement(st, summary);
    }
}

fn apply_statement(st: &Statement, summary: &mut Summary) {
    match (st.section.as_str(), st.array_table, st.key.as_str()) {
        ("general", _, "autostart") => {
            let mut names = HashSet::new();
            if let Some(commands) = parse_string_array(&st.value) {
                for command in commands {
                    let tokens = shell_tokens(&command);
                    collect_spawn_args(&tokens, &mut names);
                }
            }
            summary.spawn_names = names;
        }
        ("workspace", true, "name") => {
            if let Some(name) = parse_string_value(&st.value) {
                if !name.is_empty() {
                    summary.workspaces.insert(name);
                }
            }
        }
        ("scratchpad", true, "name") => {
            if let Some(name) = parse_string_value(&st.value) {
                if !name.is_empty() {
                    summary.scratchpads.insert(name);
                }
            }
        }
        (section, _, "workspaces") if section.starts_with("output.") => {
            if let Some(names) = parse_string_array(&st.value) {
                for name in names {
                    if !name.is_empty() {
                        summary.workspaces.insert(name);
                    }
                }
            }
        }
        ("layout", _, "gap") => {
            if let Ok(gap) = st.value.trim().parse::<i32>() {
                if (0..=100).contains(&gap) {
                    summary.gap = gap;
                }
            }
        }
        _ => {}
    }
}

/// Split text into logical TOML statements, stripping comments outside
/// strings and joining arrays/triple-quoted strings that span lines.
fn parse_statements(text: &str) -> Vec<Statement> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<Quote> = None;
    let mut bracket_depth = 0i32;
    let mut escaped = false;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(Quote::Basic) => {
                current.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    quote = None;
                }
                i += 1;
            }
            Some(Quote::Literal) => {
                current.push(c);
                if c == '\'' {
                    quote = None;
                }
                i += 1;
            }
            Some(Quote::BasicTriple) => {
                if c == '"' && chars.get(i + 1) == Some(&'"') && chars.get(i + 2) == Some(&'"') {
                    current.push_str("\"\"\"");
                    quote = None;
                    i += 3;
                } else {
                    current.push(c);
                    i += 1;
                }
            }
            Some(Quote::LiteralTriple) => {
                if c == '\'' && chars.get(i + 1) == Some(&'\'') && chars.get(i + 2) == Some(&'\'') {
                    current.push_str("'''");
                    quote = None;
                    i += 3;
                } else {
                    current.push(c);
                    i += 1;
                }
            }
            None => match c {
                '#' => {
                    while i < chars.len() && chars[i] != '\n' {
                        i += 1;
                    }
                }
                '"' => {
                    if chars.get(i + 1) == Some(&'"') && chars.get(i + 2) == Some(&'"') {
                        quote = Some(Quote::BasicTriple);
                        current.push_str("\"\"\"");
                        i += 3;
                    } else {
                        quote = Some(Quote::Basic);
                        current.push('"');
                        i += 1;
                    }
                }
                '\'' => {
                    if chars.get(i + 1) == Some(&'\'') && chars.get(i + 2) == Some(&'\'') {
                        quote = Some(Quote::LiteralTriple);
                        current.push_str("'''");
                        i += 3;
                    } else {
                        quote = Some(Quote::Literal);
                        current.push('\'');
                        i += 1;
                    }
                }
                '[' => {
                    bracket_depth += 1;
                    current.push(c);
                    i += 1;
                }
                ']' => {
                    bracket_depth -= 1;
                    current.push(c);
                    i += 1;
                }
                '\n' => {
                    if bracket_depth <= 0 {
                        push_statement(&mut out, &current);
                        current.clear();
                        bracket_depth = 0;
                    } else {
                        current.push('\n');
                    }
                    i += 1;
                }
                _ => {
                    current.push(c);
                    i += 1;
                }
            },
        }
    }
    push_statement(&mut out, &current);
    out
}

#[derive(Clone, Copy)]
enum Quote {
    Basic,
    Literal,
    BasicTriple,
    LiteralTriple,
}

fn push_statement(out: &mut Vec<Statement>, raw: &str) {
    let line = raw.trim();
    if line.is_empty() {
        return;
    }
    if let Some(rest) = line.strip_prefix("[[") {
        if let Some(name) = rest.strip_suffix("]]") {
            out.push(Statement {
                section: name.trim().to_string(),
                array_table: true,
                key: String::new(),
                value: String::new(),
            });
        }
        return;
    }
    if let Some(rest) = line.strip_prefix('[') {
        if let Some(name) = rest.strip_suffix(']') {
            out.push(Statement {
                section: name.trim().to_string(),
                array_table: false,
                key: String::new(),
                value: String::new(),
            });
        }
        return;
    }
    let Some((raw_key, raw_value)) = line.split_once('=') else {
        return;
    };
    let mut section = out
        .iter()
        .rev()
        .find(|st| st.key.is_empty() && !st.section.is_empty())
        .map(|st| st.section.clone())
        .unwrap_or_default();
    let array_table = out
        .iter()
        .rev()
        .find(|st| st.key.is_empty() && !st.section.is_empty())
        .is_some_and(|st| st.array_table);
    let key_part = raw_key.trim();
    let key_part = strip_key_quotes(key_part);
    let key;
    if section.is_empty() && key_part.contains('.') {
        if let Some((sec, last)) = key_part.rsplit_once('.') {
            section = strip_key_quotes(sec.trim()).to_string();
            key = last.trim().to_string();
        } else {
            key = key_part.to_string();
        }
    } else {
        key = key_part.to_string();
    }
    out.push(Statement {
        section,
        array_table,
        key,
        value: raw_value.trim().to_string(),
    });
}

fn strip_key_quotes(key: &str) -> &str {
    if key.len() >= 2
        && ((key.starts_with('"') && key.ends_with('"'))
            || (key.starts_with('\'') && key.ends_with('\'')))
    {
        &key[1..key.len() - 1]
    } else {
        key
    }
}

/// Parse a TOML string value (basic, literal, or triple-quoted).
fn parse_string_value(raw: &str) -> Option<String> {
    let s = raw.trim();
    if let Some(inner) = s
        .strip_prefix("\"\"\"")
        .and_then(|r| r.strip_suffix("\"\"\""))
    {
        let inner = inner.strip_prefix('\n').unwrap_or(inner);
        return Some(unescape_basic(inner));
    }
    if let Some(inner) = s.strip_prefix("'''").and_then(|r| r.strip_suffix("'''")) {
        let inner = inner.strip_prefix('\n').unwrap_or(inner);
        return Some(inner.to_string());
    }
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for c in rest.chars() {
            if escaped {
                push_escape(&mut out, c);
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                return Some(out);
            } else {
                out.push(c);
            }
        }
        return None;
    }
    if let Some(rest) = s.strip_prefix('\'') {
        return rest.find('\'').map(|end| rest[..end].to_string());
    }
    None
}

fn unescape_basic(s: &str) -> String {
    let mut out = String::new();
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            push_escape(&mut out, c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else {
            out.push(c);
        }
    }
    out
}

fn push_escape(out: &mut String, c: char) {
    match c {
        'n' => out.push('\n'),
        't' => out.push('\t'),
        'r' => out.push('\r'),
        '"' => out.push('"'),
        '\\' => out.push('\\'),
        other => out.push(other),
    }
}

/// Parse a TOML array of strings; non-string items are skipped.
fn parse_string_array(raw: &str) -> Option<Vec<String>> {
    let s = raw.trim();
    let inner = s.strip_prefix('[')?.strip_suffix(']')?;
    let parts = split_top_level(inner);
    let mut out = Vec::new();
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(value) = parse_string_value(part) {
            out.push(value);
        }
    }
    Some(out)
}

fn split_top_level(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in s.chars() {
        match quote {
            Some(q) => {
                current.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    current.push(c);
                }
                ',' => {
                    parts.push(std::mem::take(&mut current));
                }
                _ => current.push(c),
            },
        }
    }
    parts.push(current);
    parts
}

/// Extract program names from one autostart command's tokens.
fn collect_spawn_args(args: &[String], names: &mut HashSet<String>) {
    // Skip a leading `env` plus its VAR=VAL assignments and flags:
    // `env FOO=bar app`.
    let mut idx = 0;
    if args.first().map(String::as_str) == Some("env") {
        idx = 1;
        while idx < args.len() && (args[idx].starts_with('-') || args[idx].contains('=')) {
            idx += 1;
        }
    }

    let mut next_is_command = false;
    for arg in &args[idx..] {
        if next_is_command {
            // Shell command string after -c: include every token in it.
            for token in shell_tokens(arg) {
                push_name(&token, names);
            }
            next_is_command = false;
        } else if is_shell_c_flag(arg) {
            next_is_command = true;
        } else {
            push_name(arg, names);
        }
    }
}

/// `-c`, `-lc`, `-cu`... but not `--long-option`.
fn is_shell_c_flag(arg: &str) -> bool {
    arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c')
}

/// Register a token as an excluded program name. Flags and assignments are
/// skipped; the rest is basename'd and lowercased.
fn push_name(token: &str, names: &mut HashSet<String>) {
    if token.starts_with('-') || token.contains('=') {
        return;
    }
    let name = util::basename(token);
    if name.chars().any(char::is_alphanumeric) {
        names.insert(name.to_lowercase());
    }
}

/// Split a shell command string into rough tokens (quotes removed).
fn shell_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if c == '\\' && q == '"' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                ' ' | '\t' => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                '\'' | '"' => quote = Some(c),
                '\\' => escaped = true,
                _ => cur.push(c),
            },
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Resolve an include path relative to the including file's directory,
/// expanding `~`, `$VAR` and `${VAR}`.
fn resolve_include(arg: &str, dir: &Path) -> Option<PathBuf> {
    let expanded = expand_path(arg);
    let path = if let Some(rest) = expanded.strip_prefix("~/") {
        util::home_dir()?.join(rest)
    } else if expanded.starts_with('/') {
        PathBuf::from(expanded)
    } else {
        dir.join(expanded)
    };
    path.is_file().then_some(path)
}

fn expand_path(arg: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = arg.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' {
            if chars.get(i + 1) == Some(&'{') {
                if let Some(end) = chars[i + 2..].iter().position(|&c| c == '}') {
                    let name: String = chars[i + 2..i + 2 + end].iter().collect();
                    if let Ok(value) = std::env::var(&name) {
                        out.push_str(&value);
                        i += end + 3;
                        continue;
                    }
                }
            } else {
                let mut j = i + 1;
                while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                if j > i + 1 {
                    let name: String = chars[i + 1..j].iter().collect();
                    if let Ok(value) = std::env::var(&name) {
                        out.push_str(&value);
                        i = j;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(text: &str) -> Summary {
        let mut summary = Summary::default();
        let mut visited = HashSet::new();
        scan_text(text, Path::new("/tmp"), &mut summary, &mut visited, 0);
        summary
    }

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn simple_autostart() {
        let got = summary("[general]\nautostart = [\"waybar\"]\n");
        assert_eq!(got.spawn_names, set(&["waybar"]));
    }

    #[test]
    fn multiple_commands_and_arguments() {
        let got = summary("[general]\nautostart = [\"noctalia\", \"kitty -e fish\"]\n");
        assert!(got.spawn_names.contains("noctalia"));
        assert!(got.spawn_names.contains("kitty"));
        assert!(got.spawn_names.contains("fish"));
    }

    #[test]
    fn env_prefix_is_unwrapped() {
        let got = summary("[general]\nautostart = [\"env FOO=1 foot --server\"]\n");
        assert!(got.spawn_names.contains("foot"));
        assert!(!got.spawn_names.iter().any(|n| n.contains('=')));
        assert!(!got.spawn_names.contains("--server"));
    }

    #[test]
    fn shell_c_command_tokens_are_collected() {
        let got = summary("[general]\nautostart = [\"sh -c 'waybar & dunst -config x'\"]\n");
        assert!(got.spawn_names.contains("waybar"));
        assert!(got.spawn_names.contains("dunst"));
    }

    #[test]
    fn multiline_array_and_comments() {
        let got = summary(concat!(
            "[general]\n",
            "autostart = [\n",
            "  \"waybar\", # panel\n",
            "  \"dunst\",  # notifications\n",
            "]\n",
        ));
        assert_eq!(got.spawn_names, set(&["waybar", "dunst"]));
    }

    #[test]
    fn urls_inside_strings_survive_comment_stripping() {
        let got = summary("[general]\nautostart = [\"firefox https://example.com\"]\n");
        assert!(got.spawn_names.contains("firefox"));
    }

    #[test]
    fn commented_entries_are_ignored() {
        let got =
            summary("# [general]\n# autostart = [\"commed\"]\n[general]\nautostart = [\"real\"]\n");
        assert_eq!(got.spawn_names, set(&["real"]));
    }

    #[test]
    fn later_file_replaces_autostart_list() {
        let dir = std::env::temp_dir().join(format!("umbriel-resume-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("sub.toml"),
            "[general]\nautostart = [\"from_include\"]\n",
        )
        .unwrap();
        let text = "[include]\nfiles = [\"sub.toml\"]\n[general]\nautostart = [\"from_main\"]\n";
        let mut got = Summary::default();
        let mut visited = HashSet::new();
        scan_text(text, &dir, &mut got, &mut visited, 0);
        assert_eq!(got.spawn_names, set(&["from_main"]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn optional_missing_include_is_ignored() {
        let got = summary("[include.optional]\nfiles = [\"does-not-exist.toml\"]\n[general]\nautostart = [\"real\"]\n");
        assert_eq!(got.spawn_names, set(&["real"]));
    }

    #[test]
    fn include_cycles_terminate() {
        let dir = std::env::temp_dir().join(format!("umbriel-resume-cycle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.toml"),
            "[include]\nfiles = [\"b.toml\"]\n[general]\nautostart = [\"a\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("b.toml"),
            "[include]\nfiles = [\"a.toml\"]\n[general]\nautostart = [\"b\"]\n",
        )
        .unwrap();
        let mut got = Summary::default();
        let mut visited = HashSet::new();
        scan_text(
            "[include]\nfiles = [\"a.toml\"]\n",
            &dir,
            &mut got,
            &mut visited,
            0,
        );
        assert!(got.spawn_names.contains("a") || got.spawn_names.contains("b"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_declared_workspaces_scratchpads_and_gap() {
        let got = summary(concat!(
            "[layout]\n",
            "gap = 12\n",
            "[[workspace]]\n",
            "name = \"chat\"\n",
            "layout.mode = \"master\"\n",
            "[[scratchpad]]\n",
            "name = \"terminal\"\n",
            "[output.DP-1]\n",
            "workspaces = [\"web\", \"music\"]\n",
        ));
        assert_eq!(got.gap, 12);
        assert!(got.workspaces.contains("chat"));
        assert!(got.workspaces.contains("web"));
        assert!(got.workspaces.contains("music"));
        assert!(got.scratchpads.contains("terminal"));
    }

    #[test]
    fn understands_dotted_keys_and_literal_strings() {
        let got =
            summary("general.autostart = ['foot', \"kitty \\\"quoted\\\"\"]\nlayout.gap = 4\n");
        assert_eq!(got.gap, 4);
        assert!(got.spawn_names.contains("foot"));
        assert!(got.spawn_names.contains("kitty"));
    }
}
