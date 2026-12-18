use crate::agent::listing::lowercase_for_search;
use serde_json::Value;

/// Source history search tokenizes across names, with within-word subsequences and bounded typos.
#[derive(Default)]
pub(super) struct Search {
    tokens: Vec<Token>,
    workspace: ProjectField,
    branch: ProjectField,
    project: ProjectField,
    title: String,
}

impl Search {
    pub(super) fn new(query: &str) -> Self {
        let tokens = query
            .to_lowercase()
            .split(js_space)
            .filter(|token| !token.is_empty())
            .map(Token::new)
            .collect();
        Self {
            tokens,
            ..Self::default()
        }
    }

    pub(super) fn matches(&mut self, agent: &Value, project: &Value) -> bool {
        let mut title_ready = false;
        for (index, token) in self.tokens.iter().enumerate() {
            if self
                .workspace
                .matches(&project["workspaceName"], index, token)
            {
                continue;
            }
            if !title_ready {
                lowercase_for_search(agent["title"].as_str().unwrap_or(""), &mut self.title);
                title_ready = true;
            }
            let found = token_matches(token, &self.title)
                || self
                    .branch
                    .matches(&project["checkout"]["currentBranch"], index, token)
                || self.project.matches(&project["projectName"], index, token);
            if !found {
                return false;
            }
        }
        true
    }
}

// Many agents share a placement. Keep just the last value of each field, not an
// index of the directory. Earlier fields can satisfy different tokens on each row.
#[derive(Default)]
struct ProjectField {
    source: String,
    lowercase: String,
    hits: Vec<Option<bool>>,
}

impl ProjectField {
    fn matches(&mut self, value: &Value, index: usize, token: &Token) -> bool {
        let Some(text) = value.as_str().filter(|s| !s.is_empty()) else {
            return false;
        };
        if text != self.source {
            text.clone_into(&mut self.source);
            lowercase_for_search(text, &mut self.lowercase);
            self.hits.clear();
        }
        if index >= self.hits.len() {
            self.hits.resize(index + 1, None);
        }
        *self.hits[index].get_or_insert_with(|| token_matches(token, &self.lowercase))
    }
}

struct Token {
    text: String,
    utf16: Vec<u16>,
}

impl Token {
    fn new(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            utf16: text.encode_utf16().collect(),
        }
    }
}

fn token_matches(token: &Token, field: &str) -> bool {
    if field.is_empty() {
        return false;
    }
    if field.len() >= token.text.len() {
        if field.contains(&token.text) {
            return true;
        }
        for word in field
            .split(js_space)
            .filter(|w| w.len() >= token.text.len())
        {
            let mut chars = word.chars();
            if token.text.chars().all(|next| chars.any(|ch| ch == next)) {
                return true;
            }
        }
    }
    let query = &token.utf16;
    let query_length = query.len();
    if query_length <= 3 {
        return false;
    }
    let budget = if query_length <= 7 { 1 } else { MAX_TYPOS };
    field
        .split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .any(|word| {
            let word = word.as_bytes();
            if query_length == 4 {
                return word
                    .get(..4)
                    .is_some_and(|prefix| transposed(query, prefix));
            }
            matches_with_typos(query, word, budget)
        })
}

fn transposed(query: &[u16], word: &[u8]) -> bool {
    let Some(index) = query.iter().zip(word).position(|(a, b)| *a != *b as u16) else {
        return true;
    };
    index + 1 < word.len()
        && query[index] == word[index + 1] as u16
        && query[index + 1] == word[index] as u16
        && query[index + 2..]
            .iter()
            .zip(&word[index + 2..])
            .all(|(a, b)| *a == *b as u16)
}

const MAX_TYPOS: usize = 2;

fn matches_with_typos(query: &[u16], word: &[u8], budget: usize) -> bool {
    if word.len() + budget < query.len() {
        return false;
    }
    // A whole word longer than this prefix is already outside the edit budget.
    let word = &word[..word.len().min(query.len() + budget)];
    // Only diagonals |j - i| <= budget can succeed. Pad both sides so insertion
    // and deletion can read their neighbors even at the band edges.
    const CENTER: usize = MAX_TYPOS + 1;
    const WIDTH: usize = 2 * CENTER + 1;
    const OUTSIDE: [usize; WIDTH] = [MAX_TYPOS + 1; WIDTH];
    let mut older = OUTSIDE;
    let mut previous = OUTSIDE;
    for j in 0..=budget {
        previous[CENTER + j] = j;
    }
    for i in 1..=query.len() {
        let mut current = OUTSIDE;
        if i <= budget {
            current[CENTER - i] = i;
        }
        let mut best = i;
        for j in i.saturating_sub(budget).max(1)..=(i + budget).min(word.len()) {
            let k = CENTER + j - i;
            let substitution = usize::from(query[i - 1] != word[j - 1] as u16);
            let mut cost = (current[k - 1] + 1)
                .min(previous[k + 1] + 1)
                .min(previous[k] + substitution);
            if i > 1
                && j > 1
                && query[i - 1] == word[j - 2] as u16
                && query[i - 2] == word[j - 1] as u16
            {
                cost = cost.min(older[k] + 1);
            }
            current[k] = cost;
            best = best.min(cost);
        }
        if best > budget {
            return false;
        }
        older = previous;
        previous = current;
    }
    // The source also checks the query-length prefix, not every shorter prefix.
    previous[CENTER + word.len() - query.len()] <= budget
        || (word.len() > query.len() && previous[CENTER] <= budget)
}

fn js_space(character: char) -> bool {
    matches!(character,'\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn history_matches_names_and_bounded_typos_not_transcripts() {
        let agent = json!({"title":"Configure permissions","transcript":"private unique content"});
        let project = json!({"projectName":"PSESS","workspaceName":"design"});
        let mut search = Search::new("confug psess");
        assert!(search.matches(&agent, &project));
        assert!(!search.matches(&json!({"title":"Permissions"}), &project));
        assert!(search.matches(&agent, &project));
        assert!(!Search::new("unique").matches(&agent, &project));
        assert!(Search::new("desgin").matches(&agent, &project));
        assert!(!Search::new("despase").matches(&agent, &project));
    }
    #[test]
    fn four_letter_tokens_only_allow_transpositions() {
        assert!(token_matches(&Token::new("mian"), "main"));
        assert!(token_matches(&Token::new("mian"), "mainline"));
        assert!(!token_matches(&Token::new("mail"), "main"));
        assert!(!token_matches(&Token::new("labdes"), "label as design"));
    }

    #[test]
    fn history_tokens_can_move_between_fields_and_follow_changed_placements() {
        let mut search = Search::new("MAIN\u{feff}fix\u{3000}π\u{a0}psess");
        let mut project = json!({"workspaceName":"main", "projectName":"PSESS",
            "checkout":{"currentBranch":"Π"}});
        assert!(search.matches(&json!({"title":"Fix"}), &project));
        assert!(!search.matches(&json!({"title":"other"}), &project));
        project["checkout"]["currentBranch"] = json!("other");
        assert!(!search.matches(&json!({"title":"fix"}), &project));
        assert!(search.matches(&json!({"title":"fix π"}), &project));
        project["projectName"] = Value::Null;
        assert!(!search.matches(&json!({"title":"fix π"}), &project));
        project["workspaceName"] = json!("psess");
        assert!(search.matches(&json!({"title":"fix π main"}), &project));
        assert!(Search::new("\u{feff} ").matches(&Value::Null, &Value::Null));
        assert!(!Search::new("wo\u{85}rd").matches(&json!({"title":"wo rd"}), &Value::Null));
    }

    #[test]
    fn typo_budget_counts_utf16_units_and_preserves_prefix_boundaries() {
        assert!(!token_matches(&Token::new("ab𝔄cde"), "abcde"));
        assert!(token_matches(&Token::new("abc𝔄def"), "abcdef"));
        let token = Token::new("abcdefgh");
        assert!(token_matches(&token, "abefgh"));
        assert!(!token_matches(&token, "abefg"));
        assert!(token_matches(&token, "badcefgh"));
        assert!(!token_matches(&token, "badcefgi"));
        assert!(token_matches(&token, "abxdefghzzz"));
        assert!(token_matches(&token, "abxcdefzh"));
        assert!(!token_matches(&token, "abxcdefzhy"));
    }
}
