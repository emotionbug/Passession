//! Port of `@getpaseo/protocol/search/text-match` (Flutter `ui/command_center.dart`): match
//! tiers, Damerau-Levenshtein typo tolerance, multi-token field scoring and highlight
//! ranges. Offsets are char indices of the lower-cased text.

pub const TIER_EXACT: i64 = 0;
pub const TIER_WHOLE_WORD: i64 = 1;
pub const TIER_PREFIX: i64 = 2;
pub const TIER_WORD_START: i64 = 3;
pub const TIER_SUBSTRING: i64 = 4;
pub const TIER_SUBSEQUENCE: i64 = 5;
pub const TIER_FUZZY: i64 = 6;

/// One match: a tier plus where it landed. Lower is better on both, then on spread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchScore {
    pub tier: i64,
    pub offset: i64,
    pub spread: Option<i64>,
}

impl MatchScore {
    const fn new(tier: i64, offset: i64, spread: Option<i64>) -> Self {
        Self {
            tier,
            offset,
            spread,
        }
    }
}

pub fn compare_scores(a: &MatchScore, b: &MatchScore) -> std::cmp::Ordering {
    a.tier
        .cmp(&b.tier)
        .then(a.offset.cmp(&b.offset))
        .then(a.spread.unwrap_or(0).cmp(&b.spread.unwrap_or(0)))
}

#[derive(Clone, Copy, Debug)]
struct FuzzyPolicy {
    max_edits: usize,
    transpositions_only: bool,
}

/// Letters and digits of any script: Hangul inside a word is not a boundary.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric()
}

fn is_boundary(c: Option<char>) -> bool {
    c.is_none_or(|c| !is_word_char(c))
}

fn find_from(text: &[char], query: &[char], from: usize) -> Option<usize> {
    if query.len() > text.len() {
        return None;
    }
    (from..=text.len() - query.len()).find(|&i| text[i..i + query.len()] == *query)
}

fn substring_match(query: &[char], text: &[char]) -> Option<MatchScore> {
    let mut best: Option<MatchScore> = None;
    let mut position = 0;
    while position + query.len() <= text.len() {
        let Some(found) = find_from(text, query, position) else {
            break;
        };
        let before = (found > 0).then(|| text[found - 1]);
        let end = found + query.len();
        let after = text.get(end).copied();
        let starts = found == 0 || is_boundary(before);
        let ends = after.is_none() || is_boundary(after);
        let tier = if starts && ends {
            TIER_WHOLE_WORD
        } else if found == 0 {
            TIER_PREFIX
        } else if starts {
            TIER_WORD_START
        } else {
            TIER_SUBSTRING
        };
        let found_i = found as i64;
        if tier == TIER_WHOLE_WORD {
            return Some(MatchScore::new(tier, found_i, None));
        }
        if best.is_none_or(|b| tier < b.tier) {
            best = Some(MatchScore::new(tier, found_i, None));
        }
        position = found + 1;
    }
    best
}

/// Characters in order within one whitespace-delimited word.
fn subsequence_match(query: &[char], text: &[char]) -> Option<MatchScore> {
    let mut qi = 0;
    let mut first: Option<usize> = None;
    let mut last = 0;
    for (index, c) in text.iter().enumerate() {
        if qi >= query.len() {
            break;
        }
        if c.is_whitespace() {
            qi = 0;
            first = None;
            continue;
        }
        if *c != query[qi] {
            continue;
        }
        if first.is_none() {
            first = Some(index);
        }
        last = index;
        qi += 1;
    }
    let first = first.filter(|_| qi == query.len())?;
    Some(MatchScore::new(
        TIER_SUBSEQUENCE,
        first as i64,
        Some((last - first + 1) as i64),
    ))
}

/// Damerau-Levenshtein distance, abandoned once a whole row is over budget.
fn edit_distance(query: &[char], word: &[char], budget: usize) -> Option<usize> {
    if query.len().abs_diff(word.len()) > budget {
        return None;
    }
    let mut two_back: Vec<usize> = Vec::new();
    let mut previous: Vec<usize> = (0..=word.len()).collect();
    for q in 1..=query.len() {
        let mut current = vec![q];
        let mut row_best = q;
        for w in 1..=word.len() {
            let substitution = usize::from(query[q - 1] != word[w - 1]);
            let mut cost = (current[w - 1] + 1)
                .min(previous[w] + 1)
                .min(previous[w - 1] + substitution);
            if q > 1 && w > 1 && query[q - 1] == word[w - 2] && query[q - 2] == word[w - 1] {
                cost = cost.min(two_back[w - 2] + 1);
            }
            current.push(cost);
            row_best = row_best.min(cost);
        }
        if row_best > budget {
            return None;
        }
        two_back = previous;
        previous = current;
    }
    let distance = previous[word.len()];
    (distance <= budget).then_some(distance)
}

fn adjacent_transposition(query: &[char], word: &[char]) -> bool {
    if query.len() != word.len() {
        return false;
    }
    let mut index = 0;
    while index < query.len() && query[index] == word[index] {
        index += 1;
    }
    if index + 1 >= query.len() {
        return false;
    }
    query[index] == word[index + 1]
        && query[index + 1] == word[index]
        && query[index + 2..] == word[index + 2..]
}

/// Short tokens only forgive a swap; longer ones an edit or two.
fn fuzzy_policy(token: &[char]) -> Option<FuzzyPolicy> {
    match token.len() {
        0..=3 => None,
        4 => Some(FuzzyPolicy {
            max_edits: 1,
            transpositions_only: true,
        }),
        5..=7 => Some(FuzzyPolicy {
            max_edits: 1,
            transpositions_only: false,
        }),
        _ => Some(FuzzyPolicy {
            max_edits: 2,
            transpositions_only: false,
        }),
    }
}

fn fuzzy_match(query: &[char], text: &[char], policy: FuzzyPolicy) -> Option<MatchScore> {
    if policy.max_edits == 0 || query.len() <= policy.max_edits {
        return None;
    }
    let mut best: Option<MatchScore> = None;
    let mut index = 0;
    while index < text.len() {
        if !is_word_char(text[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < text.len() && is_word_char(text[index]) {
            index += 1;
        }
        let word = &text[start..index];
        let candidates = [
            word,
            &word[..query.len().min(word.len())],
            &word[..(query.len() + policy.max_edits).min(word.len())],
        ];
        for (n, candidate) in candidates.iter().enumerate() {
            if candidates[..n].contains(candidate) {
                continue;
            }
            let distance = if policy.transpositions_only {
                adjacent_transposition(query, candidate).then_some(1)
            } else {
                edit_distance(query, candidate, policy.max_edits)
            };
            let Some(distance) = distance else { continue };
            let score = MatchScore::new(TIER_FUZZY, start as i64, Some(distance as i64));
            if best.is_none_or(|b| compare_scores(&score, &b).is_lt()) {
                best = Some(score);
            }
        }
        // Offset outranks distance, so only candidates from this first matching word compete.
        if best.is_some() {
            break;
        }
    }
    best
}

struct Token {
    chars: Vec<char>,
    fuzzy: Option<FuzzyPolicy>,
}

impl Token {
    fn score(&self, text: &[char]) -> Option<MatchScore> {
        let query = self.chars.as_slice();
        if query == text {
            return Some(MatchScore::new(TIER_EXACT, 0, None));
        }
        substring_match(query, text)
            .or_else(|| subsequence_match(query, text))
            .or_else(|| {
                self.fuzzy
                    .and_then(|policy| fuzzy_match(query, text, policy))
            })
    }

    fn best(&self, fields: &[Vec<char>]) -> Option<MatchScore> {
        let mut best = None;
        for field in fields {
            if let Some(score) = self.score(field) {
                if score.tier == TIER_EXACT {
                    return Some(score);
                }
                if best.is_none_or(|b| compare_scores(&score, &b).is_lt()) {
                    best = Some(score);
                }
            }
        }
        best
    }
}

/// One query per list, with scratch space for the current row only.
pub(super) struct Matcher {
    tokens: Vec<Token>,
    fields: Vec<Vec<char>>,
    scores: Vec<MatchScore>,
}

impl Matcher {
    pub(super) fn new(query: &str, typo_tolerant: bool) -> Self {
        let tokens = query
            .trim()
            .to_lowercase()
            .split_whitespace()
            .map(|token| {
                let chars: Vec<_> = token.chars().collect();
                let fuzzy = if typo_tolerant {
                    fuzzy_policy(&chars)
                } else {
                    None
                };
                Token { chars, fuzzy }
            })
            .collect();
        Self {
            tokens,
            fields: Vec::new(),
            scores: Vec::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    fn normalize<'a>(
        &mut self,
        mut index: usize,
        fields: impl IntoIterator<Item = &'a str>,
    ) -> usize {
        for field in fields {
            if index == self.fields.len() {
                self.fields.push(Vec::new());
            }
            let text = &mut self.fields[index];
            text.clear();
            if field.is_ascii() {
                text.extend(field.bytes().map(|b| b.to_ascii_lowercase() as char));
            } else {
                // Preserve contextual casing and expansions, including final sigma and İ.
                text.extend(field.to_lowercase().chars());
            }
            index += 1;
        }
        index
    }

    /// Return the combined score and whether hidden fields were needed.
    pub(super) fn score<'a>(
        &mut self,
        visible: &[&str],
        hidden: impl IntoIterator<Item = &'a str>,
    ) -> Option<(MatchScore, bool)> {
        if self.is_empty() {
            return Some((MatchScore::new(TIER_EXACT, 0, Some(0)), false));
        }
        self.normalize(0, visible.iter().copied());
        self.scores.clear();
        for token in &self.tokens {
            let Some(best) = token.best(&self.fields[..visible.len()]) else {
                break;
            };
            self.scores.push(best);
        }
        let needs_hidden = self.scores.len() < self.tokens.len();
        if needs_hidden {
            let end = self.normalize(visible.len(), hidden);
            let hidden = &self.fields[visible.len()..end];
            let (found, remaining) = self.tokens.split_at(self.scores.len());
            // The first miss already tried every visible field. Reject it before doing
            // any more work on the other tokens.
            self.scores.push(remaining[0].best(hidden)?);
            for token in &remaining[1..] {
                self.scores.push(token.best(&self.fields[..end])?);
            }
            // The fallback ranks *all* tokens across both sets, including earlier hits.
            for (token, best) in found.iter().zip(&mut self.scores) {
                if best.tier != TIER_EXACT
                    && let Some(score) = token.best(hidden)
                    && compare_scores(&score, best).is_lt()
                {
                    *best = score;
                }
            }
        }
        let (mut tier, mut offset, mut spread) = (0, 0, 0);
        for (token, best) in self.tokens.iter().zip(&self.scores) {
            tier += best.tier;
            offset += best.offset;
            spread += best.spread.unwrap_or(token.chars.len() as i64);
        }
        Some((MatchScore::new(tier, offset, Some(spread)), needs_hidden))
    }

    pub(super) fn highlights(&mut self, text: &str) -> Vec<(usize, usize)> {
        if self.is_empty() {
            return Vec::new();
        }
        self.normalize(0, [text]);
        let text = &self.fields[0];
        let mut ranges = Vec::new();
        for token in &self.tokens {
            if let Some(score) = token.score(text) {
                match_ranges(&token.chars, text, &score, &mut ranges);
            }
        }
        ranges.sort_by_key(|r| r.0);
        ranges.dedup_by(|next, prev| {
            if next.0 > prev.0 + prev.1 {
                return false;
            }
            prev.1 = prev.1.max(next.0 + next.1 - prev.0);
            true
        });
        ranges
    }
}

/// `scoreTextFields`: every token must land in some field; the result sums each token's
/// best tier, offset and spread. `None` filters the row out.
pub fn score_text_fields(query: &str, fields: &[&str], typo_tolerant: bool) -> Option<MatchScore> {
    Matcher::new(query, typo_tolerant)
        .score(fields, [])
        .map(|(score, _)| score)
}

fn match_ranges(q: &[char], t: &[char], score: &MatchScore, ranges: &mut Vec<(usize, usize)>) {
    let offset = score.offset.max(0) as usize;
    match score.tier {
        TIER_EXACT => ranges.push((0, t.len())),
        TIER_FUZZY => {
            let mut end = offset;
            while end < t.len() && is_word_char(t[end]) {
                end += 1;
            }
            ranges.push((offset, (end - offset).max(1)));
        }
        TIER_SUBSEQUENCE => {
            let mut qi = 0;
            for (index, c) in t.iter().enumerate().skip(offset) {
                if qi >= q.len() {
                    break;
                }
                if *c != q[qi] {
                    continue;
                }
                qi += 1;
                match ranges.last_mut() {
                    Some(last) if last.0 + last.1 == index => last.1 += 1,
                    _ => ranges.push((index, 1)),
                }
            }
        }
        _ => ranges.push((offset, q.len())),
    }
}

/// `findHighlightRanges`: each token's best match in this field, merged `(start, len)` spans
/// in char indices.
pub fn highlight_ranges(query: &str, text: &str, typo_tolerant: bool) -> Vec<(usize, usize)> {
    Matcher::new(query, typo_tolerant).highlights(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tier(query: &str, text: &str) -> i64 {
        score_text_fields(query, &[text], false).unwrap().tier
    }

    #[test]
    fn tiers_rank_like_the_protocol() {
        assert_eq!(tier("main", "main"), TIER_EXACT);
        assert_eq!(tier("main", "the main branch"), TIER_WHOLE_WORD);
        assert_eq!(tier("ma", "main"), TIER_PREFIX);
        assert_eq!(tier("br", "main branch"), TIER_WORD_START);
        assert_eq!(tier("ai", "main"), TIER_SUBSTRING);
        assert_eq!(tier("mn", "main"), TIER_SUBSEQUENCE);
        assert!(score_text_fields("mn", &["m n"], false).is_none());
    }

    #[test]
    fn typo_tolerance_policies() {
        assert!(score_text_fields("setings", &["Settings"], true).is_some());
        assert_eq!(
            score_text_fields("setings", &["Settings"], false).map(|s| s.tier),
            Some(TIER_SUBSEQUENCE)
        );
        assert_eq!(
            score_text_fields("tset", &["test"], true).map(|s| s.tier),
            Some(TIER_FUZZY)
        );
        assert!(score_text_fields("abc def", &["abc"], false).is_none());
    }

    #[test]
    fn highlights_merge() {
        assert_eq!(
            highlight_ranges("new work", "New workspace", false),
            vec![(0, 3), (4, 4)]
        );
        assert_eq!(highlight_ranges("mn", "main", false), vec![(0, 1), (3, 1)]);
    }

    #[test]
    fn highlights_use_lowercase_char_indices_and_merge_overlaps_in_any_token_order() {
        assert_eq!(highlight_ranges("ος", "İ ΟΣ", false), [(3, 2)]);
        assert_eq!(highlight_ranges("main ai mn", "main", false), [(0, 4)]);
        assert_eq!(highlight_ranges("def abc cd", "abcdef", false), [(0, 6)]);
        assert_eq!(highlight_ranges("tset", "test tests", true), [(0, 4)]);
    }

    #[test]
    fn hangul_word_boundaries() {
        assert_eq!(tier("스페", "워크스페이스"), TIER_SUBSTRING);
        assert_eq!(tier("워크", "워크스페이스"), TIER_PREFIX);
        assert_eq!(tier("설정", "앱 설정"), TIER_WHOLE_WORD);
        assert_eq!(tier("열기", "설정 열기창"), TIER_WORD_START);
        let whole = score_text_fields("설정", &["설정 열기"], false).unwrap();
        let inner = score_text_fields("설정", &["환경설정"], false).unwrap();
        assert!(compare_scores(&whole, &inner).is_lt());
    }
}
