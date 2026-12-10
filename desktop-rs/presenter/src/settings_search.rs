//! Fast, allocation-minimized fuzzy search scoring for Settings and the
//! `Ctrl+K` command palette.

/// Fast case-insensitive substring check against an already-lowercased `needle`.
/// Performs zero allocations for ASCII inputs, falling back to Unicode
/// lowercasing only when non-ASCII characters are present.
#[inline]
pub fn contains_ignore_case(haystack: &str, lower_needle: &str) -> bool {
    if lower_needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && lower_needle.is_ascii() {
        let nb = lower_needle.as_bytes();
        let hb = haystack.as_bytes();
        if nb.len() > hb.len() {
            return false;
        }
        let first = nb[0];
        let last = hb.len() - nb.len();
        let mut i = 0;
        while i <= last {
            if hb[i].to_ascii_lowercase() == first {
                let mut matched = true;
                let mut j = 1;
                while j < nb.len() {
                    if hb[i + j].to_ascii_lowercase() != nb[j] {
                        matched = false;
                        break;
                    }
                    j += 1;
                }
                if matched {
                    return true;
                }
            }
            i += 1;
        }
        return false;
    }
    haystack.to_lowercase().contains(lower_needle)
}

#[inline]
fn starts_with_ignore_case(haystack: &str, lower_needle: &str) -> bool {
    if lower_needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && lower_needle.is_ascii() {
        let nb = lower_needle.as_bytes();
        let hb = haystack.as_bytes();
        if nb.len() > hb.len() {
            return false;
        }
        return hb[..nb.len()]
            .iter()
            .zip(nb.iter())
            .all(|(&h, &n)| h.to_ascii_lowercase() == n);
    }
    haystack.to_lowercase().starts_with(lower_needle)
}

/// Single-pass ASCII case-insensitive match classifying how `lower_needle`
/// matches `text`:
/// - `3`: prefix of `text`
/// - `2`: prefix of any alphanumeric word in `text`
/// - `1`: substring anywhere in `text`
/// - `0`: no match
#[inline]
fn match_rank_ignore_case(text: &str, lower_needle: &str) -> u8 {
    if lower_needle.is_empty() {
        return 3;
    }
    if text.is_ascii() && lower_needle.is_ascii() {
        let nb = lower_needle.as_bytes();
        let tb = text.as_bytes();
        let nlen = nb.len();
        if nlen > tb.len() {
            return 0;
        }
        let first = nb[0];
        let last = tb.len() - nlen;
        let mut best = 0u8;
        let mut at_word_start = true;
        let mut i = 0;
        while i <= last {
            let b = tb[i];
            let is_alnum = b.is_ascii_alphanumeric();
            if b.to_ascii_lowercase() == first {
                let mut matched = true;
                let mut j = 1;
                while j < nlen {
                    if tb[i + j].to_ascii_lowercase() != nb[j] {
                        matched = false;
                        break;
                    }
                    j += 1;
                }
                if matched {
                    if i == 0 {
                        return 3;
                    }
                    if is_alnum && at_word_start {
                        return 2;
                    }
                    best = 1;
                }
            }
            at_word_start = !is_alnum;
            i += 1;
        }
        return best;
    }
    let low = text.to_lowercase();
    if low.starts_with(lower_needle) {
        3
    } else if words(&low).any(|w| w.starts_with(lower_needle)) {
        2
    } else if low.contains(lower_needle) {
        1
    } else {
        0
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}

#[inline]
fn ascii_letter_mask(bytes: &[u8]) -> u32 {
    let mut mask = 0u32;
    for &b in bytes {
        let low = b.to_ascii_lowercase();
        if low.is_ascii_lowercase() {
            mask |= 1u32 << (low - b'a');
        } else if low.is_ascii_digit() {
            mask |= 1u32 << 26;
        }
    }
    mask
}

/// Optimal string alignment distance bounded by `max_allowed`: insertions,
/// deletions, substitutions, and swapped neighbours each cost one.
fn distance_bounded(a: &[char], b: &[char], max_allowed: usize) -> usize {
    let alen = a.len();
    let blen = b.len();
    if alen.abs_diff(blen) > max_allowed {
        return max_allowed + 1;
    }
    if alen == 0 {
        return blen;
    }
    if blen == 0 {
        return alen;
    }
    const STACK_CAP: usize = 65;
    if blen < STACK_CAP {
        let mut prev2 = [0usize; STACK_CAP];
        let mut prev1 = [0usize; STACK_CAP];
        let mut curr = [0usize; STACK_CAP];
        for (j, cell) in prev1.iter_mut().enumerate().take(blen + 1) {
            *cell = j;
        }
        let mut prev_min = 0usize;
        for i in 1..=alen {
            curr[0] = i;
            let mut row_min = i;
            for j in 1..=blen {
                let cost = usize::from(a[i - 1] != b[j - 1]);
                let mut best = (prev1[j] + 1)
                    .min(curr[j - 1] + 1)
                    .min(prev1[j - 1] + cost);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    best = best.min(prev2[j - 2] + 1);
                }
                curr[j] = best;
                if best < row_min {
                    row_min = best;
                }
            }
            if row_min > max_allowed && prev_min > max_allowed {
                return max_allowed + 1;
            }
            prev_min = row_min;
            prev2[..=blen].copy_from_slice(&prev1[..=blen]);
            prev1[..=blen].copy_from_slice(&curr[..=blen]);
        }
        return prev1[blen];
    }
    let mut prev2 = vec![0usize; blen + 1];
    let mut prev1: Vec<usize> = (0..=blen).collect();
    let mut curr = vec![0usize; blen + 1];
    let mut prev_min = 0usize;
    for i in 1..=alen {
        curr[0] = i;
        let mut row_min = i;
        for j in 1..=blen {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (prev1[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(prev2[j - 2] + 1);
            }
            curr[j] = best;
            if best < row_min {
                row_min = best;
            }
        }
        if row_min > max_allowed && prev_min > max_allowed {
            return max_allowed + 1;
        }
        prev_min = row_min;
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }
    prev1[blen]
}

/// ASCII case-insensitive bounded optimal string alignment distance using
/// zero-allocation stack buffers.
fn distance_bounded_ascii(a_lower: &[u8], b_raw: &[u8], max_allowed: usize) -> usize {
    let alen = a_lower.len();
    let blen = b_raw.len();
    if alen.abs_diff(blen) > max_allowed {
        return max_allowed + 1;
    }
    if alen == 0 {
        return blen;
    }
    if blen == 0 {
        return alen;
    }
    const STACK_CAP: usize = 65;
    if blen < STACK_CAP {
        let mut b_low = [0u8; STACK_CAP];
        for (dst, &src) in b_low.iter_mut().zip(b_raw.iter()) {
            *dst = src.to_ascii_lowercase();
        }
        let b = &b_low[..blen];
        let mut prev2 = [0usize; STACK_CAP];
        let mut prev1 = [0usize; STACK_CAP];
        let mut curr = [0usize; STACK_CAP];
        for (j, cell) in prev1.iter_mut().enumerate().take(blen + 1) {
            *cell = j;
        }
        let mut prev_min = 0usize;
        for i in 1..=alen {
            curr[0] = i;
            let mut row_min = i;
            let ai = a_lower[i - 1];
            for j in 1..=blen {
                let cost = usize::from(ai != b[j - 1]);
                let mut best = (prev1[j] + 1)
                    .min(curr[j - 1] + 1)
                    .min(prev1[j - 1] + cost);
                if i > 1 && j > 1 && ai == b[j - 2] && a_lower[i - 2] == b[j - 1] {
                    best = best.min(prev2[j - 2] + 1);
                }
                curr[j] = best;
                if best < row_min {
                    row_min = best;
                }
            }
            if row_min > max_allowed && prev_min > max_allowed {
                return max_allowed + 1;
            }
            prev_min = row_min;
            prev2[..=blen].copy_from_slice(&prev1[..=blen]);
            prev1[..=blen].copy_from_slice(&curr[..=blen]);
        }
        return prev1[blen];
    }
    let a_chars: Vec<char> = a_lower.iter().map(|&b| b as char).collect();
    let b_chars: Vec<char> = b_raw
        .iter()
        .map(|&b| b.to_ascii_lowercase() as char)
        .collect();
    distance_bounded(&a_chars, &b_chars, max_allowed)
}

#[inline]
fn near_ascii(term_lower: &[u8], term_mask: u32, word_raw: &[u8]) -> bool {
    let tlen = term_lower.len();
    if tlen < 4 {
        return false;
    }
    let allowed = if tlen >= 7 { 2 } else { 1 };
    let wlen = word_raw.len();
    if wlen + allowed < tlen {
        return false;
    }
    // Exact lower bound: every distinct ASCII letter in `term` absent from
    // `word` costs at least 1 edit (deletion or substitution).
    if (term_mask & !ascii_letter_mask(word_raw)).count_ones() as usize > allowed {
        return false;
    }
    let candidates = [tlen, tlen + 1, wlen];
    for (idx, &n) in candidates.iter().enumerate() {
        if n == 0 || n > wlen || candidates[..idx].contains(&n) {
            continue;
        }
        if distance_bounded_ascii(term_lower, &word_raw[..n], allowed) <= allowed {
            return true;
        }
    }
    false
}

fn near_chars(term: &[char], word: &str) -> bool {
    let tlen = term.len();
    if tlen < 4 {
        return false;
    }
    let allowed = if tlen >= 7 { 2 } else { 1 };
    if word.len() + allowed < tlen {
        return false;
    }
    let mut stack = ['\0'; 64];
    let heap: Vec<char>;
    let word_chars: &[char] = if word.len() <= stack.len() {
        let mut n = 0;
        for c in word.chars() {
            stack[n] = c;
            n += 1;
        }
        &stack[..n]
    } else {
        heap = word.chars().collect();
        &heap
    };
    let wlen = word_chars.len();
    if wlen + allowed < tlen {
        return false;
    }
    let candidates = [tlen, tlen + 1, wlen];
    for (idx, &n) in candidates.iter().enumerate() {
        if n == 0 || n > wlen || candidates[..idx].contains(&n) {
            continue;
        }
        if distance_bounded(term, &word_chars[..n], allowed) <= allowed {
            return true;
        }
    }
    false
}

/// A typo of `word` or of how it starts: within one edit, two from seven letters.
pub fn near(term: &str, word: &str) -> bool {
    if term.is_ascii() && word.is_ascii() {
        let lower = term.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        return near_ascii(bytes, ascii_letter_mask(bytes), word.as_bytes());
    }
    let mut stack = ['\0'; 64];
    let heap: Vec<char>;
    let chars: &[char] = if term.len() <= stack.len() {
        let mut n = 0;
        for c in term.chars() {
            stack[n] = c;
            n += 1;
        }
        &stack[..n]
    } else {
        heap = term.chars().collect();
        &heap
    };
    near_chars(chars, word)
}

fn any_word_near(term: &CompiledTerm, text: &str) -> bool {
    if term.is_ascii && text.is_ascii() {
        let tb = text.as_bytes();
        let mut i = 0;
        while i < tb.len() {
            while i < tb.len() && !tb[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let start = i;
            while i < tb.len() && tb[i].is_ascii_alphanumeric() {
                i += 1;
            }
            if i > start && near_ascii(term.text.as_bytes(), term.ascii_mask, &tb[start..i]) {
                return true;
            }
        }
        return false;
    }
    let low = text.to_lowercase();
    words(&low).any(|w| near_chars(&term.chars, w))
}

/// Pre-parsed query reused across every candidate in a single palette keystroke
/// so query lowercasing, splitting, and letter-mask extraction happen once.
#[derive(Debug, Clone)]
pub struct CompiledQuery {
    terms: Vec<CompiledTerm>,
    phrase: Option<String>,
    as_typed: u32,
}

#[derive(Debug, Clone)]
struct CompiledTerm {
    text: String,
    chars: Vec<char>,
    is_ascii: bool,
    ascii_mask: u32,
}

impl CompiledQuery {
    pub fn new(query: &str) -> Self {
        let lowered = query.to_lowercase();
        let terms: Vec<CompiledTerm> = lowered
            .split_whitespace()
            .map(|w| {
                let text = w.to_owned();
                let is_ascii = text.is_ascii();
                let ascii_mask = if is_ascii && text.len() >= 4 {
                    ascii_letter_mask(text.as_bytes())
                } else {
                    0
                };
                let chars: Vec<char> = if text.len() >= 4 {
                    text.chars().collect()
                } else {
                    Vec::new()
                };
                CompiledTerm {
                    text,
                    chars,
                    is_ascii,
                    ascii_mask,
                }
            })
            .collect();
        let phrase = (terms.len() > 1).then(|| {
            terms
                .iter()
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        });
        let as_typed = 200 * terms.len() as u32;
        Self {
            terms,
            phrase,
            as_typed,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn as_typed_threshold(&self) -> u32 {
        self.as_typed
    }
}

fn term_score_compiled(
    term: &CompiledTerm,
    label: &str,
    aliases: &[&str],
    description: &str,
    group: &str,
    allow_fuzzy: bool,
) -> Option<u32> {
    let t = term.text.as_str();
    match match_rank_ignore_case(label, t) {
        3 => return Some(1000),
        2 => return Some(900),
        1 => return Some(700),
        _ => {}
    }
    let mut alias_contains = false;
    for a in aliases {
        match match_rank_ignore_case(a, t) {
            3 | 2 => return Some(600),
            1 => alias_contains = true,
            _ => {}
        }
    }
    if alias_contains {
        return Some(500);
    }
    let desc_rank = match_rank_ignore_case(description, t);
    let group_rank = if !group.is_empty() && desc_rank < 2 {
        match_rank_ignore_case(group, t)
    } else {
        0
    };
    match desc_rank.max(group_rank) {
        3 | 2 => return Some(300),
        1 => return Some(200),
        _ => {}
    }
    if allow_fuzzy && term.chars.len() >= 4 {
        if any_word_near(term, label) {
            return Some(150);
        }
        if aliases.iter().any(|a| any_word_near(term, a)) {
            return Some(120);
        }
        if any_word_near(term, description) || (!group.is_empty() && any_word_near(term, group)) {
            return Some(50);
        }
    }
    None
}

/// The least score of a query matched as typed, every word of it.
pub fn as_typed(query: &str) -> u32 {
    200 * query.split_whitespace().count() as u32
}

/// Scores a candidate against a precompiled query with an optional trailing
/// group name (avoiding per-item `format!("{description} {group}")` allocations).
/// When `allow_fuzzy` is `false`, skips edit-distance typo checks so exact-match
/// passes run in O(text) with zero DP work.
pub fn score_compiled_with_opts(
    query: &CompiledQuery,
    label: &str,
    aliases: &[&str],
    description: &str,
    group: &str,
    allow_fuzzy: bool,
) -> Option<u32> {
    if query.terms.is_empty() {
        return Some(0);
    }
    let phrase = match &query.phrase {
        Some(p) if aliases.iter().any(|a| starts_with_ignore_case(a, p.as_str())) => 200,
        _ => 0,
    };
    query.terms.iter().try_fold(phrase, |total, term| {
        term_score_compiled(term, label, aliases, description, group, allow_fuzzy)
            .map(|s| total + s)
    })
}

/// Scores a candidate against a precompiled query with an optional trailing
/// group name (avoiding per-item `format!("{description} {group}")` allocations).
pub fn score_compiled_with_group(
    query: &CompiledQuery,
    label: &str,
    aliases: &[&str],
    description: &str,
    group: &str,
) -> Option<u32> {
    score_compiled_with_opts(query, label, aliases, description, group, true)
}

/// Scores a candidate against a precompiled query.
pub fn score_compiled(
    query: &CompiledQuery,
    label: &str,
    aliases: &[&str],
    description: &str,
) -> Option<u32> {
    score_compiled_with_group(query, label, aliases, description, "")
}

/// How well `query` matches: every word must match somewhere (higher is better).
pub fn score(query: &str, label: &str, aliases: &[&str], description: &str) -> Option<u32> {
    let compiled = CompiledQuery::new(query);
    score_compiled(&compiled, label, aliases, description)
}
