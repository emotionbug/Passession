//! Port of `composer/autocomplete.dart`: slash command and @file mention detection, client
//! commands, tiered fuzzy ranking and the popover's option/selection model. Text indices are
//! UTF-8 byte offsets, the unit of Makepad's `TextInput` cursor.

use super::json::*;
use serde_json::Value;
use std::rc::Rc;

#[derive(Debug)]
struct Token {
    mode: AutocompleteMode,
    start: usize,
    end: usize,
    query: String,
}

/// Scan only the word containing the caret. Slashes terminate commands, but
/// not paths; an email-like @ can be part of an earlier file mention.
fn active_token(before: &str) -> Option<(AutocompleteMode, usize)> {
    let mut file = true;
    let mut command = true;
    let mut chars = before.char_indices().rev().peekable();
    while let Some((at, ch)) = chars.next() {
        match ch {
            '"' | '\'' => break,
            c if c.is_whitespace() => break,
            '<' | '>' => file = false,
            '@' if file => {
                if !chars
                    .peek()
                    .is_some_and(|&(_, c)| c.is_ascii_alphanumeric() || matches!(c, '_' | '+'))
                {
                    return Some((AutocompleteMode::File, at));
                }
            }
            '/' => {
                if command && chars.peek().is_none_or(|&(_, c)| c.is_whitespace()) {
                    return Some((AutocompleteMode::Command, at));
                }
                command = false;
            }
            _ => {}
        }
    }
    None
}

pub struct ClientCommand {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub description_key: &'static str,
}

/// client-slash-commands CLIENT_SLASH_COMMANDS.
pub const CLIENT_SLASH_COMMANDS: &[ClientCommand] = &[
    ClientCommand {
        name: "exit",
        aliases: &["quit", "q"],
        description_key: "composer.clientCommands.archiveAgent",
    },
    ClientCommand {
        name: "clear",
        aliases: &["new"],
        description_key: "composer.clientCommands.freshDraft",
    },
];

/// resolveClientSlashCommand: the canonical name of a whole-text client command.
pub fn resolve_client_slash_command(text: &str, has_attachments: bool) -> Option<&'static str> {
    if has_attachments {
        return None;
    }
    let trimmed = text.trim();
    let name = trimmed.strip_prefix('/')?;
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        return None;
    }
    CLIENT_SLASH_COMMANDS
        .iter()
        .find(|command| command.name == name || command.aliases.contains(&name))
        .map(|command| command.name)
}

const TIER_EXACT: i64 = 0;
const TIER_WHOLE_WORD: i64 = 1;
const TIER_PREFIX: i64 = 2;
const TIER_WORD_START: i64 = 3;
const TIER_SUBSTRING: i64 = 4;
const TIER_SUBSEQUENCE: i64 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchScore {
    pub tier: i64,
    pub offset: i64,
    pub spread: i64,
}

fn boundary(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(c) => !(c.is_ascii_lowercase() || c.is_ascii_digit()),
    }
}

fn score_match(q: &[char], text: &str) -> Option<MatchScore> {
    let t: Vec<char> = text.to_lowercase().chars().collect();
    if q.is_empty() || t == q {
        return Some(MatchScore {
            tier: TIER_EXACT,
            offset: 0,
            spread: 0,
        });
    }
    let mut best: Option<MatchScore> = None;
    if q.len() <= t.len() {
        for found in 0..=(t.len() - q.len()) {
            if t[found..found + q.len()] != q[..] {
                continue;
            }
            let starts = found == 0 || boundary(Some(t[found - 1]));
            let ends = found + q.len() >= t.len() || boundary(t.get(found + q.len()).copied());
            let tier = if starts && ends {
                TIER_WHOLE_WORD
            } else if found == 0 {
                TIER_PREFIX
            } else if starts {
                TIER_WORD_START
            } else {
                TIER_SUBSTRING
            };
            let offset = found as i64;
            if best.is_none_or(|b| tier < b.tier || (tier == b.tier && offset < b.offset)) {
                best = Some(MatchScore {
                    tier,
                    offset,
                    spread: 0,
                });
            }
        }
    }
    if best.is_some() {
        return best;
    }
    let (mut qi, mut first, mut last) = (0usize, -1i64, -1i64);
    let mut ti = 0usize;
    while ti < t.len() && qi < q.len() {
        if t[ti].is_whitespace() {
            qi = 0;
            first = -1;
            last = -1;
            ti += 1;
            continue;
        }
        if t[ti] == q[qi] {
            if first == -1 {
                first = ti as i64;
            }
            last = ti as i64;
            qi += 1;
        }
        ti += 1;
    }
    if qi != q.len() || first == -1 {
        return None;
    }
    Some(MatchScore {
        tier: TIER_SUBSEQUENCE,
        offset: first,
        spread: last - first + 1,
    })
}

pub fn compare_match_scores(a: &MatchScore, b: &MatchScore) -> std::cmp::Ordering {
    a.tier
        .cmp(&b.tier)
        .then(a.offset.cmp(&b.offset))
        .then(a.spread.cmp(&b.spread))
}

/// A command candidate: (name, aliases, argumentHint, description, client command).
type CommandEntry = (String, Vec<String>, String, String, bool);

#[derive(Clone, Debug, PartialEq)]
pub struct AutocompleteOption {
    pub id: String,
    pub label: String,
    /// "command", "file" or "directory".
    pub kind: String,
    pub detail: Option<String>,
    /// For client commands this is a localization key.
    pub description: Option<String>,
    pub client_command: bool,
    pub entry_path: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutocompleteMode {
    Command,
    File,
}

/// What a key press did to the popover.
#[derive(Clone, Debug, PartialEq)]
pub enum AutocompleteKey {
    Ignored,
    Moved,
    Select(AutocompleteOption),
    Escape,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavKey {
    Up,
    Down,
    Tab,
    Enter,
    Escape,
}

/// hooks/use-agent-autocomplete.ts + use-autocomplete.ts state. File lookups are issued by
/// the owner when [`ComposerAutocomplete::update`] requests a debounced fetch.
#[derive(Default)]
pub struct ComposerAutocomplete {
    token: Option<Token>,
    pub provider_commands: Vec<Value>,
    pub commands_loading: bool,
    pub commands_error: Option<String>,
    pub is_draft: bool,
    /// Why commands cannot be listed yet (draft without a model), a localization key.
    pub draft_empty_key: Option<&'static str>,
    pub can_load_files: bool,
    file_entries: Vec<Value>,
    file_pending: bool,
    file_error: Option<String>,
    file_generation: u64,
    pub selected_index: Option<usize>,
    pub options: Rc<[AutocompleteOption]>,
}

impl ComposerAutocomplete {
    pub fn new() -> Self {
        Self {
            can_load_files: true,
            ..Default::default()
        }
    }

    pub fn mode(&self) -> Option<AutocompleteMode> {
        self.token.as_ref().map(|t| t.mode)
    }

    pub fn visible(&self) -> bool {
        match self.mode() {
            Some(AutocompleteMode::Command) => {
                !self.commands_loading || self.draft_empty_key.is_some()
            }
            Some(AutocompleteMode::File) => self.can_load_files,
            None => false,
        }
    }

    pub fn is_loading(&self) -> bool {
        match self.mode() {
            Some(AutocompleteMode::Command) => self.commands_loading && self.options.is_empty(),
            Some(AutocompleteMode::File) => self.file_pending && self.options.is_empty(),
            None => false,
        }
    }

    pub fn error_message(&self) -> Option<&str> {
        match self.mode() {
            Some(AutocompleteMode::Command) => self.commands_error.as_deref(),
            Some(AutocompleteMode::File) => self.file_error.as_deref(),
            None => None,
        }
    }

    pub fn loading_key(&self) -> &'static str {
        if self.mode() == Some(AutocompleteMode::File) {
            "agentAutocomplete.searchingWorkspace"
        } else {
            "agentAutocomplete.loadingCommands"
        }
    }

    pub fn empty_key(&self) -> &'static str {
        if self.mode() == Some(AutocompleteMode::File) {
            "agentAutocomplete.noFiles"
        } else {
            self.draft_empty_key
                .unwrap_or("agentAutocomplete.noCommands")
        }
    }

    /// The editor owns the text. Moving an unchanged token only moves the
    /// replacement range, even if the text before or after it was edited.
    pub fn update(&mut self, text: &str, cursor: usize) -> bool {
        let end = text.floor_char_boundary(cursor.min(text.len()));
        let next = active_token(&text[..end]);
        if let Some((mode, start)) = next {
            let query = &text[start + 1..end];
            if let Some(token) = &mut self.token
                && token.mode == mode
                && token.query == query
                && (mode == AutocompleteMode::File || (token.start == 0) == (start == 0))
            {
                token.start = start;
                token.end = end;
                return false;
            }
            self.token = Some(Token {
                mode,
                start,
                end,
                query: query.to_owned(),
            });
        } else if self.token.take().is_none() {
            return false;
        }
        self.refresh_token()
    }

    /// Invalidate old responses immediately, not when the debounce expires.
    pub(super) fn refresh_token(&mut self) -> bool {
        self.file_generation += 1;
        self.file_entries.clear();
        self.file_error = None;
        self.file_pending = self.can_load_files && self.mode() == Some(AutocompleteMode::File);
        self.selected_index = None;
        self.rebuild();
        self.file_pending
    }

    pub fn set_commands(&mut self, commands: Vec<Value>, loading: bool, error: Option<String>) {
        self.provider_commands = commands;
        self.commands_loading = loading;
        self.commands_error = error;
        if self.mode() == Some(AutocompleteMode::Command) {
            self.rebuild();
        }
    }

    pub fn pending_file_fetch(&self) -> Option<(u64, String)> {
        let token = self.token.as_ref()?;
        self.file_pending
            .then(|| (self.file_generation, token.query.clone()))
    }

    /// Accept only a response for the current token and workspace.
    pub fn files_loaded(
        &mut self,
        generation: u64,
        query: &str,
        result: Result<Vec<Value>, String>,
    ) {
        if !self.file_pending
            || generation != self.file_generation
            || self.token.as_ref().is_none_or(|t| t.query != query)
        {
            return;
        }
        match result {
            Ok(entries) => {
                self.file_entries = entries
                    .into_iter()
                    .filter(|e| matches!(s(get(e, "kind")), "file" | "directory"))
                    .collect();
                self.file_error = None;
            }
            Err(error) => self.file_error = Some(error),
        }
        self.file_pending = false;
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.options = self.build_options().into();
        if self.options.is_empty() {
            self.selected_index = None;
        } else if self.selected_index.is_none_or(|i| i >= self.options.len()) {
            self.selected_index = Some(self.options.len() - 1);
        }
    }

    fn build_options(&self) -> Vec<AutocompleteOption> {
        if !self.visible() {
            return Vec::new();
        }
        if self.mode() == Some(AutocompleteMode::File) {
            return self
                .file_entries
                .iter()
                .rev()
                .map(|entry| AutocompleteOption {
                    id: format!("{}:{}", s(get(entry, "kind")), s(get(entry, "path"))),
                    label: owned(get(entry, "path")),
                    kind: owned(get(entry, "kind")),
                    detail: None,
                    description: None,
                    client_command: false,
                    entry_path: Some(owned(get(entry, "path"))),
                })
                .collect();
        }
        let Some(slash) = &self.token else {
            return Vec::new();
        };
        // (name, aliases, argumentHint, description, client)
        let mut entries: Vec<CommandEntry> = Vec::new();
        if slash.start == 0 {
            let mut claimed: Vec<String> = Vec::new();
            for command in CLIENT_SLASH_COMMANDS {
                if !self.is_draft {
                    entries.push((
                        command.name.into(),
                        command.aliases.iter().map(|a| a.to_string()).collect(),
                        String::new(),
                        command.description_key.into(),
                        true,
                    ));
                }
                claimed.push(command.name.into());
                claimed.extend(command.aliases.iter().map(|a| a.to_string()));
            }
            for command in &self.provider_commands {
                let name = owned(get(command, "name"));
                if !claimed.contains(&name) {
                    entries.push(provider_entry(command));
                }
            }
        } else {
            for command in &self.provider_commands {
                if s(get(command, "kind")) == "skill" {
                    entries.push(provider_entry(command));
                }
            }
        }
        if !slash.query.is_empty() {
            let query: Vec<_> = slash.query.to_lowercase().chars().collect();
            let mut scored: Vec<(MatchScore, CommandEntry)> = entries
                .into_iter()
                .filter_map(|entry| {
                    let score = std::iter::once(&entry.0)
                        .chain(&entry.1)
                        .filter_map(|name| score_match(&query, name))
                        .min_by(compare_match_scores)?;
                    Some((score, entry))
                })
                .collect();
            scored.sort_by(|a, b| compare_match_scores(&a.0, &b.0).then_with(|| a.1.0.cmp(&b.1.0)));
            entries = scored.into_iter().map(|(_, entry)| entry).collect();
        }
        entries
            .into_iter()
            .rev()
            .map(|(name, _, hint, description, client)| AutocompleteOption {
                id: name.clone(),
                label: format!("/{name}"),
                kind: "command".into(),
                detail: if hint.is_empty() { None } else { Some(hint) },
                description: Some(description),
                client_command: client,
                entry_path: None,
            })
            .collect()
    }

    /// use-autocomplete.ts onKeyPress. `repeat` marks auto-repeat key events (navigation only).
    pub fn handle_key(&mut self, key: NavKey, repeat: bool) -> AutocompleteKey {
        if !self.visible() || self.options.is_empty() {
            return AutocompleteKey::Ignored;
        }
        let count = self.options.len();
        match key {
            NavKey::Up | NavKey::Down => {
                let down = key == NavKey::Down;
                self.selected_index = Some(match self.selected_index {
                    None => {
                        if down {
                            0
                        } else {
                            count - 1
                        }
                    }
                    Some(index) if down => (index % count + 1) % count,
                    Some(index) => (index % count + count - 1) % count,
                });
                AutocompleteKey::Moved
            }
            NavKey::Tab | NavKey::Enter if !repeat => {
                let index = self
                    .selected_index
                    .filter(|i| *i < count)
                    .unwrap_or(count - 1);
                AutocompleteKey::Select(self.options[index].clone())
            }
            NavKey::Escape
                if !repeat
                    && self.mode() == Some(AutocompleteMode::Command)
                    && self.token.as_ref().is_some_and(|t| t.start == 0) =>
            {
                AutocompleteKey::Escape
            }
            _ => AutocompleteKey::Ignored,
        }
    }

    /// Resolve against the current editor, not the snapshot from a lookup.
    pub fn applied(&self, text: &str, option: &AutocompleteOption) -> Option<(String, usize)> {
        let token = self.token.as_ref()?;
        let marker = match token.mode {
            AutocompleteMode::Command if option.kind == "command" => '/',
            AutocompleteMode::File if option.entry_path.is_some() => '@',
            _ => return None,
        };
        if text.get(token.start..token.end)?.strip_prefix(marker)? != token.query {
            return None;
        }
        let suffix = &text[token.end..];
        let replacement = option.entry_path.as_deref().unwrap_or(&option.id);
        let mut next = String::with_capacity(token.start + replacement.len() + suffix.len() + 2);
        next.push_str(&text[..token.start]);
        if marker == '/' {
            next.push('/');
            next.push_str(replacement);
            if suffix.is_empty() {
                next.push(' ');
            }
        } else {
            next.push('"');
            for c in replacement.chars() {
                if c == '"' {
                    next.push('\\');
                }
                next.push(c);
            }
            next.push('"');
        }
        let caret = next.len();
        next.push_str(suffix);
        Some((next, caret))
    }
}

fn provider_entry(command: &Value) -> CommandEntry {
    (
        owned(get(command, "name")),
        list_ref(get(command, "aliases"))
            .iter()
            .map(display)
            .collect(),
        owned(get(command, "argumentHint")),
        owned(get(command, "description")),
        false,
    )
}

/// The popover strips the ⚡ emoji and variation selector from labels and descriptions.
pub fn clean_label(value: &str) -> String {
    value
        .replace(['\u{26A1}', '\u{FE0F}'], "")
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn completion_uses_the_current_utf8_range_without_restarting_the_same_lookup() {
        let mut menu = ComposerAutocomplete::new();
        assert!(menu.update("@src/a@host", 11));
        let (generation, query) = menu.pending_file_fetch().unwrap();
        assert_eq!(query, "src/a@host");
        let prefix = "이전 @src/a@host";
        let text = format!("{prefix}다음");
        assert!(!menu.update(&text, prefix.len() + 1));
        menu.files_loaded(
            generation,
            &query,
            Ok(vec![json!({"kind":"file","path":"a\"b"})]),
        );
        let option = menu.options.last().unwrap();
        assert_eq!(
            menu.applied(&text, option),
            Some(("이전 \"a\\\"b\"다음".into(), "이전 \"a\\\"b\"".len()))
        );
    }

    #[test]
    fn stale_results_cannot_be_selected_during_debounce_or_after_failure() {
        let mut menu = ComposerAutocomplete::new();
        assert!(menu.update("@old", 4));
        let (first, _) = menu.pending_file_fetch().unwrap();
        assert!(menu.update("@new", 4));
        menu.files_loaded(
            first,
            "old",
            Ok(vec![json!({"kind":"file","path":"old.rs"})]),
        );
        assert_eq!(
            menu.handle_key(NavKey::Tab, false),
            AutocompleteKey::Ignored
        );
        let (current, _) = menu.pending_file_fetch().unwrap();
        menu.files_loaded(
            current,
            "new",
            Ok(vec![json!({"kind":"file","path":"new.rs"})]),
        );
        assert_eq!(menu.options[0].label, "new.rs");
        assert!(menu.update("@other", 6));
        let (last, _) = menu.pending_file_fetch().unwrap();
        menu.files_loaded(last, "other", Err("offline".into()));
        assert_eq!(menu.error_message(), Some("offline"));
        assert_eq!(
            menu.handle_key(NavKey::Enter, false),
            AutocompleteKey::Ignored
        );
    }

    #[test]
    fn only_the_current_word_can_open_a_menu() {
        for text in [
            "/one/two",
            "/one 'two",
            "@file>",
            "a+b@host",
            "before/after",
            "한글\u{2003}",
        ] {
            assert_eq!(active_token(text), None, "{text}");
        }
        let mut menu = ComposerAutocomplete::new();
        menu.set_commands(vec![json!({"name":"compact"})], false, None);
        menu.update("/com 뒤", 4);
        assert_eq!(
            menu.applied("/com 뒤", menu.options.last().unwrap()),
            Some(("/compact 뒤".into(), 8))
        );
    }
}
