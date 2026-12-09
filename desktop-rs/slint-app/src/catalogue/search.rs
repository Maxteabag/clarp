use super::Entry;

/// How well `query` matches an entry in the app's language or in English:
/// the better of the two, so a setting is found by its English words too.
pub fn entry_score(query: &str, entry: &Entry) -> Option<u32> {
    let english = score(query, entry.label, entry.aliases, entry.description);
    if clarp_core::i18n::current() == "en" {
        return english;
    }
    let shown = score(query, &entry.label_text(), entry.aliases, &entry.description_text());
    shown.max(english)
}


fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
}

/// Optimal string alignment distance: insertions, deletions, substitutions
/// and swapped neighbours each cost one.
fn distance(a: &[char], b: &[char]) -> usize {
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..=b.len() {
        rows[0][j] = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1).min(rows[i][j - 1] + 1).min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

/// A typo of `word` or of how it starts (as long as the term or one letter
/// longer): within one edit, two from seven letters.
pub(super) fn near(term: &str, word: &str) -> bool {
    let term: Vec<char> = term.chars().collect();
    if term.len() < 4 {
        return false;
    }
    let word: Vec<char> = word.chars().collect();
    let allowed = if term.len() >= 7 { 2 } else { 1 };
    let lengths = [term.len(), term.len() + 1, word.len()];
    lengths.iter().filter(|n| **n > 0 && **n <= word.len()).any(|n| distance(&term, &word[..*n]) <= allowed)
}

/// How well one lowercase term matches: the label first (from its start,
/// then a word's start, then anywhere), then an alias, then the description,
/// then a typo of any of them.
fn term_score(term: &str, label: &str, aliases: &[String], description: &str) -> Option<u32> {
    let starts = |text: &str| words(text).any(|w| w.starts_with(term));
    let score = if label.starts_with(term) {
        1000
    } else if starts(label) {
        900
    } else if label.contains(term) {
        700
    } else if aliases.iter().any(|a| a.starts_with(term) || starts(a)) {
        600
    } else if aliases.iter().any(|a| a.contains(term)) {
        500
    } else if starts(description) {
        300
    } else if description.contains(term) {
        200
    } else if words(label).any(|w| near(term, w)) {
        150
    } else if aliases.iter().any(|a| words(a).any(|w| near(term, w))) {
        120
    } else if words(description).any(|w| near(term, w)) {
        50
    } else {
        return None;
    };
    Some(score)
}

/// The least score of a query matched as typed, every word of it (a typo
/// alone scores less): once something matches as typed, the typos go.
pub fn as_typed(query: &str) -> u32 {
    200 * query.split_whitespace().count() as u32
}

/// How well `query` matches: every word must match somewhere (higher is
/// better); None when one does not. An empty query matches everything.
pub fn score(query: &str, label: &str, aliases: &[&str], description: &str) -> Option<u32> {
    let label = label.to_lowercase();
    let description = description.to_lowercase();
    let aliases: Vec<String> = aliases.iter().map(|a| a.to_lowercase()).collect();
    let terms: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_owned).collect();
    // The whole query as one alias ("left bar") is worth more than its words apart.
    let phrase = if terms.len() > 1 && aliases.iter().any(|a| a.starts_with(&terms.join(" "))) { 200 } else { 0 };
    terms.iter().try_fold(phrase, |total, term| term_score(term, &label, &aliases, &description).map(|s| total + s))
}

