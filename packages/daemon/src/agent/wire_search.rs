use serde_json::Value;

/// Source history search tokenizes across names, with within-word subsequences and bounded typos.
pub(super) struct Search {
    tokens: Vec<Token>,
    scratch: Scratch,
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
            scratch: Scratch::default(),
        }
    }

    pub(super) fn matches(&mut self, agent: &Value, project: &Value) -> bool {
        if self.tokens.is_empty() {
            return true;
        }
        let fields = [
            &project["workspaceName"],
            &agent["title"],
            &project["checkout"]["currentBranch"],
            &project["projectName"],
        ]
        .map(|v| v.as_str().unwrap_or("").to_lowercase());
        self.tokens.iter().all(|token| {
            fields
                .iter()
                .any(|field| token_matches(token, field, &mut self.scratch))
        })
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

fn token_matches(token: &Token, field: &str, scratch: &mut Scratch) -> bool {
    if field.contains(&token.text) {
        return true;
    }
    for word in field.split(js_space) {
        let mut chars = token.text.chars();
        let mut next = chars.next();
        for ch in word.chars() {
            if next == Some(ch) {
                next = chars.next();
            }
        }
        if next.is_none() {
            return true;
        }
    }
    let query = &token.utf16;
    let query_length = query.len();
    if query_length <= 3 {
        return false;
    }
    let budget = if query_length <= 7 { 1 } else { 2 };
    for word in field
        .split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .filter(|w| !w.is_empty())
    {
        let lengths = [
            word.len(),
            word.len().min(query_length),
            word.len().min(query_length + budget),
        ];
        for (position, length) in lengths.into_iter().enumerate() {
            if lengths[..position].contains(&length) {
                continue;
            }
            let word = &word.as_bytes()[..length];
            if query_length == 4 {
                if word.len() != query_length {
                    continue;
                }
                let Some(index) = query.iter().zip(word).position(|(a, b)| *a != *b as u16) else {
                    return true;
                };
                if index + 1 < word.len()
                    && query[index] == word[index + 1] as u16
                    && query[index + 1] == word[index] as u16
                    && query[index + 2..]
                        .iter()
                        .zip(&word[index + 2..])
                        .all(|(a, b)| *a == *b as u16)
                {
                    return true;
                }
            } else if scratch.distance(query, word, budget) {
                return true;
            }
        }
    }
    false
}
#[derive(Default)]
struct Scratch {
    previous: Vec<usize>,
    current: Vec<usize>,
    older: Vec<usize>,
}
impl Scratch {
    fn distance(&mut self, query: &[u16], word: &[u8], budget: usize) -> bool {
        if query.len().abs_diff(word.len()) > budget {
            return false;
        }
        self.previous.clear();
        self.previous.extend(0..=word.len());
        self.current.resize(word.len() + 1, 0);
        self.older.resize(word.len() + 1, 0);
        for i in 1..=query.len() {
            self.current[0] = i;
            let mut best = i;
            for j in 1..=word.len() {
                let substitution = usize::from(query[i - 1] != word[j - 1] as u16);
                let mut cost = (self.current[j - 1] + 1)
                    .min(self.previous[j] + 1)
                    .min(self.previous[j - 1] + substitution);
                if i > 1
                    && j > 1
                    && query[i - 1] == word[j - 2] as u16
                    && query[i - 2] == word[j - 1] as u16
                {
                    cost = cost.min(self.older[j - 2] + 1);
                }
                self.current[j] = cost;
                best = best.min(cost);
            }
            if best > budget {
                return false;
            }
            std::mem::swap(&mut self.older, &mut self.previous);
            std::mem::swap(&mut self.previous, &mut self.current);
        }
        self.previous[word.len()] <= budget
    }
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
        let mut scratch = Scratch::default();
        assert!(token_matches(&Token::new("mian"), "main", &mut scratch));
        assert!(!token_matches(&Token::new("mail"), "main", &mut scratch));
        assert!(!token_matches(
            &Token::new("labdes"),
            "Label as Design".to_lowercase().as_str(),
            &mut scratch
        ));
    }
}
