//! Full-text search: the `simple` text-search configuration, canonical
//! `tsvector`/`tsquery` text values, and the `@@` match.
//!
//! Values are carried as `TEXT` in the reference engine's canonical form — a `tsvector` is
//! `'brown':3 'fox':4 'quick':2` (lexemes sorted, always quoted, positions ascending) and a
//! `tsquery` is `'fox' & !'lazy'` — so no storage/type-system change is needed; a dedicated
//! `ColumnType` can later adopt the same encoding.
//!
//! Two configurations are implemented, both aiming for byte-exact parity with the reference engine on plain-word
//! input: **`simple`** (lowercase only) and **`english`** (the Snowball stopword list plus a
//! from-scratch Snowball English / Porter2 stemmer, `english` being the reference engine's default configuration).
//! Honest scope (anti-silent-wrong): other configurations, the reference engine's compound token classes
//! (email/url/host/file, hyphenated compounds), and weight/prefix suffixes are rejected loudly
//! rather than producing near-but-not-equal results. Phrase search (`<->`/`<N>`,
//! `phraseto_tsquery`, `tsquery_phrase`) is implemented with position-accurate matching.

use crate::error::Error;

/// The reference engine caps a lexeme position at 16383; larger positions are clamped.
const MAX_POSITION: u32 = 16_383;
/// The reference engine stores at most 256 positions per lexeme; the rest are dropped.
const MAX_POSITIONS_PER_LEXEME: usize = 256;

/// A syntax error in a `tsquery`, with the reference engine's SQLSTATE (42601 `syntax_error`).
fn syntax_error(input: &str) -> Error {
    Error::Coded {
        message: format!("syntax error in tsquery: {input:?}"),
        sqlstate: "42601",
    }
}

/// The reference engine's error for a phrase distance outside `0..=16384` (`22023`
/// `invalid_parameter_value`).
fn phrase_distance_error() -> Error {
    Error::Coded {
        message: "distance in phrase operator must be an integer value between zero and 16384 \
                  inclusive"
            .to_owned(),
        sqlstate: "22023",
    }
}

/// A supported text-search configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Config {
    /// Lowercase only — no stemming, no stopwords.
    Simple,
    /// The reference engine's `english`: the Snowball stopword list plus the Snowball English (Porter2) stemmer.
    English,
    /// NusaDB's `indonesian`: an Indonesian stopword list plus a dictionary-free, rule-based
    /// (Nazief-Adriani style) Indonesian stemmer. The reference engine has no Indonesian
    /// configuration, so this is NusaDB's own; see [`indonesian`].
    Indonesian,
}

/// Resolve a configuration name; any other name is a loud reject (not near-parity).
fn check_config(config: &str) -> Result<Config, Error> {
    if config.eq_ignore_ascii_case("simple") {
        Ok(Config::Simple)
    } else if config.eq_ignore_ascii_case("english") {
        Ok(Config::English)
    } else if config.eq_ignore_ascii_case("indonesian") {
        Ok(Config::Indonesian)
    } else {
        Err(Error::ObjectNotFound(format!(
            "text search configuration {config:?} does not exist (available: 'simple', \
             'english', 'indonesian')"
        )))
    }
}

/// Normalize one lowercased token under `config`: `None` drops it (a stopword), `Some` keeps the
/// (possibly stemmed) lexeme. A token containing a digit maps to the reference engine's `numword` class, which the
/// `english` configuration sends to the *simple* dictionary — no stopword check, no stemming.
fn normalize_lexeme(config: Config, lexeme: &str) -> Option<String> {
    match config {
        Config::Simple => Some(lexeme.to_owned()),
        Config::English => {
            if lexeme.chars().any(|c| c.is_ascii_digit()) {
                Some(lexeme.to_owned())
            } else if is_stopword(lexeme) {
                None
            } else {
                Some(porter2::stem(lexeme))
            }
        },
        Config::Indonesian => {
            if lexeme.chars().any(|c| c.is_ascii_digit()) {
                Some(lexeme.to_owned())
            } else if is_stopword_id(lexeme) {
                None
            } else {
                Some(indonesian::stem(lexeme))
            }
        },
    }
}

/// The Snowball English stopword list, exactly as the reference engine's `english.stop` ships it (sorted for binary
/// search). The lone `s`/`t`/`don` entries are the apostrophe fragments (`it's` tokenizes to
/// `it` + `s`).
const STOPWORDS: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "did",
    "do",
    "does",
    "doing",
    "don",
    "down",
    "during",
    "each",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "me",
    "more",
    "most",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "same",
    "she",
    "should",
    "so",
    "some",
    "such",
    "t",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "will",
    "with",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

/// Whether `word` (lowercased) is an English stopword.
fn is_stopword(word: &str) -> bool {
    STOPWORDS.binary_search(&word).is_ok()
}

/// The Snowball English (Porter2) stemmer.
///
/// A from-scratch implementation of the Snowball English stemming algorithm (the successor to the
/// Porter stemmer; public specification at snowballstem.org), which is what the reference engine's `english_stem`
/// dictionary runs — so `to_tsvector('english', …)` output can be compared byte-for-byte with the reference engine.
/// `y` is marked as the consonant `Y` when word-initial or after a vowel; R1/R2 are the standard
/// regions (with the special `gener`/`commun`/`arsen` R1 prefixes); the steps follow the published
/// algorithm, including its two exception lists.
mod porter2 {
    #![allow(
        clippy::indexing_slicing,
        reason = "every index and slice is bounds-guarded by a length check in the same expression"
    )]

    /// Doubled consonant endings undone by step 1b.
    const DOUBLES: &[&str] = &["bb", "dd", "ff", "gg", "mm", "nn", "pp", "rr", "tt"];

    /// Whether `w[i]` is a vowel (`a e i o u y` — the marked consonant `Y` is not).
    fn is_vowel(w: &[char], i: usize) -> bool {
        matches!(w.get(i), Some('a' | 'e' | 'i' | 'o' | 'u' | 'y'))
    }

    /// Whether the word ends with `suffix`; if so, returns the index where the suffix starts.
    fn suffix_at(w: &[char], suffix: &str) -> Option<usize> {
        let n = suffix.chars().count();
        let start = w.len().checked_sub(n)?;
        if w[start..].iter().copied().eq(suffix.chars()) {
            Some(start)
        } else {
            None
        }
    }

    /// The longest suffix of `w` among `suffixes`; returns `(index into suffixes, start)`.
    fn longest_suffix(w: &[char], suffixes: &[&str]) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        for (i, suffix) in suffixes.iter().enumerate() {
            if let Some(start) = suffix_at(w, suffix)
                && best.is_none_or(|(_, s)| start < s)
            {
                best = Some((i, start));
            }
        }
        best
    }

    /// Replace the tail of `w` from `start` with `replacement`.
    fn replace_from(w: &mut Vec<char>, start: usize, replacement: &str) {
        w.truncate(start);
        w.extend(replacement.chars());
    }

    /// Compute R1 and R2: R1 begins after the first non-vowel that follows a vowel (with the special
    /// `gener`/`commun`/`arsen` prefixes), R2 the same rule applied within R1.
    fn mark_regions(w: &[char]) -> (usize, usize) {
        let region_after = |from: usize| -> usize {
            let mut i = from;
            while i < w.len() && !is_vowel(w, i) {
                i += 1;
            }
            while i < w.len() && is_vowel(w, i) {
                i += 1;
            }
            // `i` sits on the first non-vowel after the vowel run; the region starts after it.
            if i < w.len() { i + 1 } else { w.len() }
        };
        let r1 = ["gener", "commun", "arsen"]
            .iter()
            .find_map(|prefix| {
                let n = prefix.chars().count();
                (w.len() >= n && w[..n].iter().copied().eq(prefix.chars())).then_some(n)
            })
            .unwrap_or_else(|| region_after(0));
        let r2 = region_after(r1);
        (r1, r2)
    }

    /// Whether the word ends in a short syllable: a vowel followed by a non-vowel other than `w`/`x`/`Y`
    /// and preceded by a non-vowel — or, for a two-letter word, a vowel followed by a non-vowel.
    fn ends_short_syllable(w: &[char]) -> bool {
        let n = w.len();
        if n == 2 {
            return is_vowel(w, 0) && !is_vowel(w, 1);
        }
        n >= 3
            && !is_vowel(w, n - 3)
            && is_vowel(w, n - 2)
            && !is_vowel(w, n - 1)
            && !matches!(w[n - 1], 'w' | 'x' | 'Y')
    }

    /// Step 1a: plural-ish `s` suffixes.
    fn step_1a(w: &mut Vec<char>) {
        if let Some(start) = suffix_at(w, "sses") {
            replace_from(w, start, "ss");
        } else if let Some(start) = suffix_at(w, "ied").or_else(|| suffix_at(w, "ies")) {
            // More than one letter before the suffix -> `i`, else `ie` (`ties` -> `tie`, `cries` -> `cri`).
            let replacement = if start > 1 { "i" } else { "ie" };
            replace_from(w, start, replacement);
        } else if suffix_at(w, "us").is_some() || suffix_at(w, "ss").is_some() {
            // Leave as-is.
        } else if let Some(start) = suffix_at(w, "s") {
            // Delete if a vowel exists before the letter immediately preceding the `s`.
            if (0..start.saturating_sub(1)).any(|i| is_vowel(w, i)) {
                w.truncate(start);
            }
        }
    }

    /// Step 1b: `eed`/`ed`/`ing` families.
    fn step_1b(w: &mut Vec<char>, r1: usize) {
        const SUFFIXES: &[&str] = &["ingly", "eedly", "edly", "eed", "ing", "ed"];
        let Some((idx, start)) = longest_suffix(w, SUFFIXES) else {
            return;
        };
        if SUFFIXES[idx] == "eed" || SUFFIXES[idx] == "eedly" {
            if start >= r1 {
                replace_from(w, start, "ee");
            }
            return;
        }
        // ed / edly / ing / ingly: delete when the preceding part contains a vowel, then repair.
        if !(0..start).any(|i| is_vowel(w, i)) {
            return;
        }
        w.truncate(start);
        if ["at", "bl", "iz"].iter().any(|s| suffix_at(w, s).is_some()) {
            w.push('e');
        } else if DOUBLES.iter().any(|d| suffix_at(w, d).is_some()) {
            w.pop();
        } else if r1 >= w.len() && ends_short_syllable(w) {
            w.push('e');
        }
    }

    /// Step 1c: final `y`/`Y` -> `i` after a non-vowel that is not the first letter.
    fn step_1c(w: &mut [char]) {
        let n = w.len();
        if n >= 3
            && matches!(w[n - 1], 'y' | 'Y')
            && !is_vowel(w, n - 2)
            && let Some(last) = w.last_mut()
        {
            *last = 'i';
        }
    }

    /// Step 2 suffix table: `(suffix, replacement)`; the special `ogi` and `li` rows are handled apart.
    const STEP2: &[(&str, &str)] = &[
        ("ization", "ize"),
        ("ational", "ate"),
        ("fulness", "ful"),
        ("ousness", "ous"),
        ("iveness", "ive"),
        ("tional", "tion"),
        ("biliti", "ble"),
        ("lessli", "less"),
        ("entli", "ent"),
        ("ation", "ate"),
        ("alism", "al"),
        ("aliti", "al"),
        ("ousli", "ous"),
        ("iviti", "ive"),
        ("fulli", "ful"),
        ("enci", "ence"),
        ("anci", "ance"),
        ("abli", "able"),
        ("izer", "ize"),
        ("ator", "ate"),
        ("alli", "al"),
        ("bli", "ble"),
        ("ogi", "og"),
        ("li", ""),
    ];

    /// Step 2: derivational suffixes, longest match first, in R1.
    fn step_2(w: &mut Vec<char>, r1: usize) {
        let suffixes: Vec<&str> = STEP2.iter().map(|(s, _)| *s).collect();
        let Some((idx, start)) = longest_suffix(w, &suffixes) else {
            return;
        };
        if start < r1 {
            return; // longest match wins; a failed condition does not fall back to a shorter suffix
        }
        let (suffix, replacement) = STEP2[idx];
        match suffix {
            // `ogi` -> `og` only when preceded by `l`; `li` deleted only after a valid li-ending.
            "ogi" => {
                if start > 0 && w.get(start - 1) == Some(&'l') {
                    replace_from(w, start, "og");
                }
            },
            "li" => {
                if start > 0
                    && matches!(
                        w.get(start - 1),
                        Some('c' | 'd' | 'e' | 'g' | 'h' | 'k' | 'm' | 'n' | 'r' | 't')
                    )
                {
                    w.truncate(start);
                }
            },
            _ => replace_from(w, start, replacement),
        }
    }

    /// Step 3: more derivational suffixes, longest match first, in R1 (`ative` needs R2).
    fn step_3(w: &mut Vec<char>, r1: usize, r2: usize) {
        const STEP3: &[(&str, &str)] = &[
            ("ational", "ate"),
            ("tional", "tion"),
            ("alize", "al"),
            ("icate", "ic"),
            ("iciti", "ic"),
            ("ative", ""),
            ("ical", "ic"),
            ("ness", ""),
            ("ful", ""),
        ];
        let suffixes: Vec<&str> = STEP3.iter().map(|(s, _)| *s).collect();
        let Some((idx, start)) = longest_suffix(w, &suffixes) else {
            return;
        };
        if start < r1 {
            return;
        }
        let (suffix, replacement) = STEP3[idx];
        if suffix == "ative" {
            if start >= r2 {
                w.truncate(start);
            }
            return;
        }
        replace_from(w, start, replacement);
    }

    /// Step 4: residual suffixes, longest match first, in R2 (`ion` needs a preceding `s`/`t`).
    fn step_4(w: &mut Vec<char>, r2: usize) {
        const STEP4: &[&str] = &[
            "ement", "ance", "ence", "able", "ible", "ment", "ant", "ent", "ism", "ate", "iti",
            "ous", "ive", "ize", "ion", "al", "er", "ic",
        ];
        let Some((idx, start)) = longest_suffix(w, STEP4) else {
            return;
        };
        if start < r2 {
            return;
        }
        if STEP4[idx] == "ion" {
            if start > 0 && matches!(w.get(start - 1), Some('s' | 't')) {
                w.truncate(start);
            }
            return;
        }
        w.truncate(start);
    }

    /// Step 5: final `e`/`l` cleanup.
    fn step_5(w: &mut Vec<char>, r1: usize, r2: usize) {
        let n = w.len();
        if n == 0 {
            return;
        }
        if w[n - 1] == 'e' {
            // Delete a final `e` in R2, or in R1 when not preceded by a short syllable.
            if n > r2 || (n > r1 && !ends_short_syllable(&w[..n - 1])) {
                w.pop();
            }
        } else if w[n - 1] == 'l' && n > r2 && n >= 2 && w[n - 2] == 'l' {
            w.pop();
        }
    }

    /// The word-level exception list applied before the algorithm proper.
    fn exception1(word: &str) -> Option<&str> {
        let mapped = match word {
            "skis" => "ski",
            "skies" => "sky",
            "dying" => "die",
            "lying" => "lie",
            "tying" => "tie",
            "idly" => "idl",
            "gently" => "gentl",
            "ugly" => "ugli",
            "early" => "earli",
            "only" => "onli",
            "singly" => "singl",
            // Invariant forms the algorithm must not touch.
            "sky" | "news" | "howe" | "atlas" | "cosmos" | "bias" | "andes" => word,
            _ => return None,
        };
        Some(mapped)
    }

    /// The invariant forms recognized after step 1a; the algorithm stops on them.
    fn is_exception2(w: &[char]) -> bool {
        let word: String = w.iter().collect();
        matches!(
            word.as_str(),
            "inning"
                | "outing"
                | "canning"
                | "herring"
                | "earring"
                | "proceed"
                | "exceed"
                | "succeed"
        )
    }

    /// Stem one lowercased word with the Snowball English (Porter2) algorithm.
    pub(super) fn stem(word: &str) -> String {
        if word.chars().count() <= 2 {
            return word.to_owned();
        }
        if let Some(exception) = exception1(word) {
            return exception.to_owned();
        }
        let mut w: Vec<char> = word.chars().collect();
        // Prelude: strip one leading apostrophe; mark consonant `y` as `Y` (word-initial or post-vowel).
        if w.first() == Some(&'\'') {
            w.remove(0);
        }
        if w.first() == Some(&'y') {
            w[0] = 'Y';
        }
        for i in 1..w.len() {
            if w[i] == 'y' && is_vowel(&w, i - 1) {
                w[i] = 'Y';
            }
        }
        let (r1, r2) = mark_regions(&w);
        // Step 0: possessive apostrophe suffixes (longest of `'s'`, `'s`, `'`).
        for suffix in ["'s'", "'s", "'"] {
            if let Some(start) = suffix_at(&w, suffix) {
                w.truncate(start);
                break;
            }
        }
        step_1a(&mut w);
        if is_exception2(&w) {
            return w.into_iter().collect();
        }
        step_1b(&mut w, r1);
        step_1c(&mut w);
        step_2(&mut w, r1);
        step_3(&mut w, r1, r2);
        step_4(&mut w, r2);
        step_5(&mut w, r1, r2);
        w.into_iter()
            .map(|c| if c == 'Y' { 'y' } else { c })
            .collect()
    }
}

/// The `indonesian` text-search configuration's stopword list and stemmer.
///
/// The reference engine ships no Indonesian configuration, so there is no external output to match:
/// NusaDB provides its own. The stemmer is dictionary-free and rule-based, in the Nazief-Adriani
/// confix-stripping style — it removes an inflectional particle, then a possessive pronoun, then a
/// derivational suffix, then up to three derivational prefixes with the standard morphological
/// (assimilation) rules. It is deterministic, which is the property full-text search needs: a query
/// word and a document word reduce to the same lexeme, so inflected forms of one root match each
/// other. Being dictionary-free it cannot always recover the historically-elided letter of an
/// ambiguous `mem-`/`meng-` form, nor tell a genuine root that merely looks affixed (e.g. `sekolah`)
/// from a real prefix; it stems such words consistently anyway, which keeps search matching sound
/// even where the recovered stem is not the true root. The unit tests pin this behavior.
mod indonesian {
    const fn is_vowel(c: u8) -> bool {
        matches!(c, b'a' | b'e' | b'i' | b'o' | b'u')
    }

    /// Vowel count, a proxy for syllables: a root normally keeps at least two.
    fn syllables(w: &str) -> usize {
        w.bytes().filter(|&c| is_vowel(c)).count()
    }

    /// A candidate stem is only accepted if it still looks like a word: at least two letters, at
    /// least one of them a vowel.
    fn plausible(w: &str) -> bool {
        w.len() >= 2 && w.bytes().any(is_vowel)
    }

    /// Strip `suffix` from `w` only if what remains is still plausible.
    fn strip<'a>(w: &'a str, suffix: &str) -> Option<&'a str> {
        w.strip_suffix(suffix).filter(|r| plausible(r))
    }

    /// Strip `prefix` from `w` only if the remainder keeps two syllables — a real root minimum that
    /// stops a root beginning like a prefix (e.g. `pergi`, `perlu`) from being stripped to one
    /// syllable. The monosyllabic `menge-`/`penge-` roots are handled before this and are exempt.
    fn strip_pre_root<'a>(w: &'a str, prefix: &str) -> Option<&'a str> {
        w.strip_prefix(prefix).filter(|r| syllables(r) >= 2)
    }

    /// Remove one inflectional particle (`-lah`/`-kah`/`-tah`/`-pun`).
    fn remove_particle(w: &str) -> &str {
        for s in ["lah", "kah", "tah", "pun"] {
            if let Some(r) = strip(w, s) {
                return r;
            }
        }
        w
    }

    /// Remove one possessive pronoun (`-ku`/`-mu`/`-nya`). `-nya` is checked before `-mu`/`-ku`.
    fn remove_possessive(w: &str) -> &str {
        for s in ["nya", "ku", "mu"] {
            if let Some(r) = strip(w, s) {
                return r;
            }
        }
        w
    }

    /// The two-letter class of `w`'s leading prefix, for the forbidden prefix+suffix check.
    fn prefix_class(w: &str) -> &'static str {
        for p in ["di", "ke", "se", "be", "te", "me", "pe"] {
            if w.starts_with(p) {
                return p;
            }
        }
        ""
    }

    /// The derivational suffix `w` ends with (`kan`/`an`/`i`), for the forbidden-combination check.
    fn suffix_class(w: &str) -> &'static str {
        if w.ends_with("kan") {
            "kan"
        } else if w.ends_with("an") {
            "an"
        } else if w.ends_with('i') {
            "i"
        } else {
            ""
        }
    }

    /// Prefix+suffix pairs Indonesian morphology does not form; when the word carries such a pair the
    /// suffix is left in place (the prefix, not the suffix, is the real affix).
    fn forbidden(prefix: &str, suffix: &str) -> bool {
        [
            ("be", "i"),
            ("di", "an"),
            ("ke", "i"),
            ("ke", "an"),
            ("me", "an"),
            ("se", "i"),
            ("se", "kan"),
        ]
        .contains(&(prefix, suffix))
    }

    /// Remove a derivational suffix (`-kan`/`-an`/`-i`). `-kan` is tried before `-an`; `-i` is not
    /// stripped after a vowel (a diphthong ending like `pantai` keeps it).
    fn remove_suffix(w: &str) -> &str {
        // A derivational suffix is only removed if the remaining stem still has two syllables, so a
        // two-syllable root that merely ends in these letters (e.g. `makan`, `jalan`) is left whole.
        if let Some(r) = strip(w, "kan").filter(|r| syllables(r) >= 2) {
            return r;
        }
        if let Some(r) = strip(w, "an").filter(|r| syllables(r) >= 2) {
            return r;
        }
        if let Some(r) = w.strip_suffix('i')
            && syllables(r) >= 2
            && !r.bytes().last().is_some_and(is_vowel)
        {
            return r;
        }
        w
    }

    /// Restore the consonant elided after a nasal prefix: `men-`/`pen-` before a vowel came from a
    /// `t-` root, `mem-`/`pem-` before a vowel from a `p-` root. Before a consonant nothing was
    /// elided.
    fn restore(rest: &str, consonant: char) -> String {
        if rest.bytes().next().is_some_and(is_vowel) {
            format!("{consonant}{rest}")
        } else {
            rest.to_owned()
        }
    }

    /// Remove one derivational prefix with its assimilation rule, returning the shorter form (which
    /// may have an elided consonant restored). Returns the word unchanged when it carries no
    /// recognized prefix or removal would leave an implausible stem.
    fn remove_prefix(w: &str) -> String {
        // A monosyllabic root takes `menge-`/`penge-` (e.g. `mengecat` -> `cat`).
        for p in ["menge", "penge"] {
            if let Some(r) = w.strip_prefix(p)
                && plausible(r)
            {
                return r.to_owned();
            }
        }
        // `meny-`/`peny-` always come from an `s-` root.
        for p in ["meny", "peny"] {
            if let Some(r) = w.strip_prefix(p) {
                let restored = format!("s{r}");
                if syllables(&restored) >= 2 {
                    return restored;
                }
            }
        }
        // `meng-`/`peng-`: strip only. Which of a `k-` root or a vowel-initial root produced a
        // vowel-initial remainder is dictionary-dependent, so the prefix is removed without guessing.
        for p in ["meng", "peng"] {
            if let Some(r) = strip_pre_root(w, p) {
                return r.to_owned();
            }
        }
        // `men-`/`pen-` before a vowel restore a `t-` root; `mem-`/`pem-` before a vowel a `p-` root.
        for (p, c) in [("men", 't'), ("pen", 't')] {
            if let Some(r) = w.strip_prefix(p) {
                let restored = restore(r, c);
                if syllables(&restored) >= 2 {
                    return restored;
                }
            }
        }
        for (p, c) in [("mem", 'p'), ("pem", 'p')] {
            if let Some(r) = w.strip_prefix(p) {
                let restored = restore(r, c);
                if syllables(&restored) >= 2 {
                    return restored;
                }
            }
        }
        // `belajar`/`pelajar` are the fixed `bel-`/`pel-` forms; otherwise these fall to `be-`/`pe-`.
        for p in ["belajar", "pelajar"] {
            if w.starts_with(p) {
                return w.replacen(&p[..3], "", 1);
            }
        }
        // Plain and second-order prefixes.
        for p in [
            "ter", "ber", "per", "di", "ke", "se", "me", "pe", "be", "te",
        ] {
            if let Some(r) = strip_pre_root(w, p) {
                return r.to_owned();
            }
        }
        w.to_owned()
    }

    /// Stem one lowercased Indonesian word by confix stripping. Non-ASCII or short (<= 2 syllable)
    /// words are returned unchanged.
    pub(super) fn stem(word: &str) -> String {
        if !word.is_ascii() || syllables(word) <= 2 {
            return word.to_owned();
        }
        let after_particle = remove_particle(word);
        let after_possessive = remove_possessive(after_particle);
        // Whether a forbidden prefix+suffix pair is present decides whether the suffix is the real
        // affix: if it is forbidden, the suffix stays and only the prefix is stripped.
        let keep_suffix = forbidden(
            prefix_class(after_possessive),
            suffix_class(after_possessive),
        );
        // Remove up to three stacked prefixes first, so a root that ends in a suffix's letters
        // (e.g. `makan` in `dimakan`) is exposed before suffix removal can over-strip it.
        let mut cur = after_possessive.to_owned();
        for _ in 0..3 {
            let next = remove_prefix(&cur);
            if next == cur || syllables(&next) == 0 {
                break;
            }
            cur = next;
        }
        // Then a single derivational suffix, unless a forbidden pair kept it.
        if !keep_suffix {
            let stemmed = remove_suffix(&cur).to_owned();
            cur = stemmed;
        }
        if plausible(&cur) {
            cur
        } else {
            word.to_owned()
        }
    }
}

/// The Indonesian stopword list — the common function words dropped from an `indonesian` tsvector.
/// Sorted for binary search.
const STOPWORDS_ID: &[&str] = &[
    "acara",
    "ada",
    "adalah",
    "adanya",
    "agar",
    "akan",
    "aku",
    "amat",
    "antara",
    "apa",
    "apabila",
    "apakah",
    "atas",
    "atau",
    "bagai",
    "bagaimana",
    "bagi",
    "bahkan",
    "bahwa",
    "banyak",
    "banyaknya",
    "beberapa",
    "begini",
    "begitu",
    "belum",
    "berapa",
    "bila",
    "bisa",
    "boleh",
    "buat",
    "bukan",
    "dahulu",
    "dalam",
    "dan",
    "dapat",
    "dari",
    "demi",
    "demikian",
    "dengan",
    "di",
    "dia",
    "dini",
    "hampir",
    "hanya",
    "harus",
    "hingga",
    "ia",
    "ialah",
    "ini",
    "itu",
    "jadi",
    "jangan",
    "jika",
    "juga",
    "kalau",
    "kami",
    "kamu",
    "kan",
    "kapan",
    "karena",
    "ke",
    "kecuali",
    "kemudian",
    "kepada",
    "kita",
    "lagi",
    "lain",
    "lalu",
    "lebih",
    "maka",
    "mana",
    "masih",
    "maupun",
    "melainkan",
    "memang",
    "mengapa",
    "mereka",
    "merupakan",
    "meski",
    "meskipun",
    "mungkin",
    "namun",
    "nya",
    "oleh",
    "pada",
    "padahal",
    "paling",
    "para",
    "pun",
    "saat",
    "saja",
    "sama",
    "sambil",
    "sampai",
    "sangat",
    "saya",
    "sebab",
    "sebagai",
    "sebuah",
    "sedang",
    "sedangkan",
    "segera",
    "sehingga",
    "sejak",
    "sekali",
    "sekarang",
    "selain",
    "selama",
    "seluruh",
    "sementara",
    "sendiri",
    "seorang",
    "sepanjang",
    "seperti",
    "serta",
    "sesuatu",
    "setelah",
    "setiap",
    "siapa",
    "sini",
    "situ",
    "suatu",
    "sudah",
    "supaya",
    "tak",
    "tanpa",
    "tapi",
    "telah",
    "tentang",
    "terhadap",
    "tersebut",
    "tetapi",
    "tiap",
    "tidak",
    "untuk",
    "walau",
    "walaupun",
    "yaitu",
    "yakni",
    "yang",
];

/// Whether `word` (lowercased) is an Indonesian stopword.
fn is_stopword_id(word: &str) -> bool {
    STOPWORDS_ID.binary_search(&word).is_ok()
}

/// Tokenize `text` under the `simple` configuration: maximal alphanumeric runs, lowercased, with
/// 1-based positions. Everything else (punctuation, whitespace, `_`) separates tokens.
fn tokenize_simple(text: &str) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let mut position = 0u32;
    let mut current = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            current.extend(c.to_lowercase());
        } else if !current.is_empty() {
            position = position.saturating_add(1);
            out.push((std::mem::take(&mut current), position.min(MAX_POSITION)));
        }
    }
    if !current.is_empty() {
        position = position.saturating_add(1);
        out.push((current, position.min(MAX_POSITION)));
    }
    out
}

/// Quote a lexeme for the canonical output form: always single-quoted, interior `'` doubled.
fn quote_lexeme(lexeme: &str) -> String {
    let mut out = String::with_capacity(lexeme.len() + 2);
    out.push('\'');
    for c in lexeme.chars() {
        if c == '\'' {
            out.push('\'');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// `to_tsvector(config, text)` — tokenize `text` under `config` into the reference engine's canonical `tsvector` form.
///
/// Canonical: lexemes sorted (byte order), each quoted, positions ascending and deduplicated. Under
/// `english`, stopwords are dropped but still consume positions (`a fat cat` -> `'cat':3 'fat':2`),
/// and the remaining lexemes are stemmed — both like the reference engine.
///
/// # Errors
/// [`Error::Unsupported`] for an unimplemented configuration.
pub fn to_tsvector(config: &str, text: &str) -> Result<String, Error> {
    let config = check_config(config)?;
    let mut by_lexeme: std::collections::BTreeMap<String, Vec<u32>> =
        std::collections::BTreeMap::new();
    for (token, position) in tokenize_simple(text) {
        let Some(lexeme) = normalize_lexeme(config, &token) else {
            continue; // a stopword: dropped, but its position stays consumed
        };
        let positions = by_lexeme.entry(lexeme).or_default();
        // Positions arrive ascending; dedup (a clamped tail repeats 16383) and cap the count.
        if positions.len() < MAX_POSITIONS_PER_LEXEME && positions.last() != Some(&position) {
            positions.push(position);
        }
    }
    let mut out = String::new();
    for (lexeme, positions) in &by_lexeme {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&quote_lexeme(lexeme));
        out.push(':');
        for (i, position) in positions.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&position.to_string());
        }
    }
    Ok(out)
}

/// Validate and canonicalize a `tsvector` literal — the `'…'::tsvector` cast.
///
/// Unlike [`to_tsvector`] it applies no dictionary: the lexemes are kept verbatim (no tokenizing,
/// stemming, or case folding), only re-ordered into canonical form — lexemes sorted (byte order),
/// each quoted, its positions sorted, deduplicated, and ascending, with any `A`-`C` weight letter
/// preserved (`D`, the default, is elided). A malformed literal is a loud `42601` syntax error.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed tsvector literal.
pub fn parse_tsvector(input: &str) -> Result<String, Error> {
    Ok(canonicalize_entries(parse_tsvector_entries(input)?))
}

/// Merge parsed `tsvector` entries into the canonical text form: lexemes sorted (byte order, via
/// `BTreeMap`), each quoted, its positions sorted, deduplicated, and ascending, keeping the strongest
/// weight when a position repeats, with any `A`-`C` weight letter rendered (`D`, the default,
/// elided). Shared by the `::tsvector` cast, `setweight`, and `tsvector ||`.
fn canonicalize_entries(entries: Vec<TsvEntry>) -> String {
    let mut by_lexeme: std::collections::BTreeMap<String, std::collections::BTreeMap<u32, u8>> =
        std::collections::BTreeMap::new();
    for entry in entries {
        let slot = by_lexeme.entry(entry.lexeme).or_default();
        for wp in entry.positions {
            let weight = slot.entry(wp.pos).or_insert(wp.weight);
            *weight = (*weight).max(wp.weight);
        }
    }
    let mut out = String::new();
    for (lexeme, positions) in &by_lexeme {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&quote_lexeme(lexeme));
        for (i, (pos, weight)) in positions.iter().enumerate() {
            out.push(if i == 0 { ':' } else { ',' });
            out.push_str(&pos.to_string());
            // Weight classes 3/2/1 render as A/B/C; class 0 (`D`, the default) is not printed.
            let letter = match weight {
                3 => Some('A'),
                2 => Some('B'),
                1 => Some('C'),
                _ => None,
            };
            if let Some(letter) = letter {
                out.push(letter);
            }
        }
    }
    out
}

/// `length(tsvector)` — the number of distinct lexemes in a `tsvector` (positions/weights ignored).
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed `tsvector`.
pub fn tsvector_length(input: &str) -> Result<i32, Error> {
    let mut lexemes = std::collections::BTreeSet::new();
    for entry in parse_tsvector_entries(input)? {
        lexemes.insert(entry.lexeme);
    }
    Ok(i32::try_from(lexemes.len()).unwrap_or(i32::MAX))
}

/// `strip(tsvector)` — drop every position and weight, keeping the distinct lexemes only (sorted,
/// quoted). `strip('cat:1A dog:2,3 fox:4B')` -> `'cat' 'dog' 'fox'`.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed `tsvector`.
pub fn strip(input: &str) -> Result<String, Error> {
    let mut lexemes = std::collections::BTreeSet::new();
    for entry in parse_tsvector_entries(input)? {
        lexemes.insert(entry.lexeme);
    }
    let mut out = String::new();
    for lexeme in &lexemes {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&quote_lexeme(lexeme));
    }
    Ok(out)
}

/// Resolve a `setweight` weight argument to its class number (`A`=3, `B`=2, `C`=1, `D`=0),
/// case-insensitively. Any other spelling is the reference engine's `22023` error.
fn parse_weight(weight: &str) -> Result<u8, Error> {
    let mut chars = weight.chars();
    match (chars.next(), chars.next()) {
        (Some(c @ ('A'..='D' | 'a'..='d')), None) => Ok(weight_class(c)),
        _ => Err(Error::Coded {
            message: format!("unrecognized weight: {weight:?}"),
            sqlstate: "22023",
        }),
    }
}

/// `setweight(tsvector, weight)` — reweight every position.
///
/// Every position's weight class becomes `weight` (one of `A`/`B`/`C`/`D`, `D` rendering as no
/// suffix), overwriting any existing weight. A position-less lexeme is unchanged (a weight attaches
/// to a position). `setweight('cat:1 dog:2,3','A')` -> `'cat':1A 'dog':2A,3A`.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed `tsvector`, or a `22023`-coded [`Error::Coded`]
/// for an unrecognized weight letter.
pub fn setweight(input: &str, weight: &str) -> Result<String, Error> {
    let class = parse_weight(weight)?;
    let mut entries = parse_tsvector_entries(input)?;
    for entry in &mut entries {
        for wp in &mut entry.positions {
            wp.weight = class;
        }
    }
    Ok(canonicalize_entries(entries))
}

/// `tsvector || tsvector` — concatenate two `tsvector`s.
///
/// The second operand's positions are shifted up by the first operand's maximum position (0 if it
/// has none), then the two are merged and canonicalized. `'cat:1 dog:2' || 'bird:1 cat:2'` ->
/// `'bird':3 'cat':1,4 'dog':2`.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed `tsvector` operand.
pub fn tsvector_concat(left: &str, right: &str) -> Result<String, Error> {
    let left_entries = parse_tsvector_entries(left)?;
    let maxpos = left_entries
        .iter()
        .flat_map(|e| e.positions.iter().map(|wp| wp.pos))
        .max()
        .unwrap_or(0);
    let mut combined = left_entries;
    for mut entry in parse_tsvector_entries(right)? {
        for wp in &mut entry.positions {
            wp.pos = wp.pos.saturating_add(maxpos).min(MAX_POSITION);
        }
        combined.push(entry);
    }
    Ok(canonicalize_entries(combined))
}

/// `numnode(tsquery)` — the number of nodes (lexemes plus `&`/`|`/`!`/`<->` operators) in a `tsquery`. The
/// empty query has none. `numnode('(cat & dog) | !fox')` = 6.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed `tsquery`, or [`Error::Unsupported`] for an
/// unimplemented weight form.
pub fn numnode(input: &str) -> Result<i32, Error> {
    Ok(parse_tsquery_operand(input)?.map_or(0, |parsed| count_nodes(&parsed.query)))
}

/// Count the nodes of a parsed query: each lexeme and each `&`/`|`/`!`/`<->` operator is one
/// node (a chain of `n` operands holds `n - 1` operators).
fn count_nodes(query: &TsQuery) -> i32 {
    match query {
        TsQuery::Lexeme(_) => 1,
        TsQuery::Not(inner) => 1 + count_nodes(inner),
        TsQuery::And(operands) | TsQuery::Or(operands) => {
            let operators = i32::try_from(operands.len()).unwrap_or(i32::MAX) - 1;
            operands.iter().fold(operators, |n, q| n + count_nodes(q))
        },
        TsQuery::Phrase(first, rest) => rest.iter().fold(
            i32::try_from(rest.len()).unwrap_or(i32::MAX) + count_nodes(first),
            |n, (_, q)| n + count_nodes(q),
        ),
    }
}

/// Parse a `tsquery` value operand for the combine/count operators, case-preserving (the value is
/// already canonical). The empty query is `None` — the identity the reference engine gives it under
/// `&`/`|` and `!`.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed `tsquery`, or [`Error::Unsupported`] for an
/// unimplemented weight form.
fn parse_tsquery_operand(input: &str) -> Result<Option<Parsed>, Error> {
    if input.trim().is_empty() {
        return Ok(None);
    }
    parse_tsquery_with_case(input, false).map(Some)
}

/// `tsquery && tsquery` — combine two queries with `&` (AND); an empty operand is the identity (the
/// other side alone). `('cat | dog') && 'fox'` -> `( 'cat' | 'dog' ) & 'fox'`.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed operand, or [`Error::Unsupported`] for an
/// unimplemented weight form.
pub fn ts_and(left: &str, right: &str) -> Result<String, Error> {
    combine(left, right, Operator::And)
}

/// `tsquery || tsquery` — combine two queries with `|` (OR); an empty operand is the identity (the
/// other side alone). `'cat' || 'dog'` -> `'cat' | 'dog'`.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed operand, or [`Error::Unsupported`] for an
/// unimplemented weight form.
pub fn ts_or(left: &str, right: &str) -> Result<String, Error> {
    combine(left, right, Operator::Or)
}

/// Combine two `tsquery` operands with `operator` (`&` or `|`), rendering the result canonically. An
/// empty operand drops out, leaving the other side (or the empty query if both are empty).
fn combine(left: &str, right: &str, operator: Operator) -> Result<String, Error> {
    let combined = match (parse_tsquery_operand(left)?, parse_tsquery_operand(right)?) {
        (Some(l), Some(r)) => Some(operator.apply(l, r)?),
        (one, other) => one.or(other),
    };
    Ok(render_or_empty(
        combined.as_ref().map(|parsed| &parsed.query),
    ))
}

/// `!! tsquery` — negate a query with `!`; the empty query stays empty. `!!'cat'` -> `!'cat'`.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed operand, or [`Error::Unsupported`] for an
/// unimplemented weight form.
pub fn ts_not(input: &str) -> Result<String, Error> {
    let negated = parse_tsquery_operand(input)?
        .map(Parsed::negated)
        .transpose()?;
    Ok(render_or_empty(
        negated.as_ref().map(|parsed| &parsed.query),
    ))
}

/// Render a (possibly empty) query to its canonical text form; the empty query is `""`.
fn render_or_empty(query: Option<&TsQuery>) -> String {
    query.map_or_else(String::new, |q| {
        let mut out = String::new();
        q.render(&mut out);
        out
    })
}

/// The positions at which a query node matches under phrase (positional) evaluation: a finite
/// list of `[lo, hi]` extents, or — for a negated operand, which matches "everywhere else" — the
/// cofinite complement of the end positions in `exc` (each excluded match spanning `width`).
enum Extents {
    Fin(Vec<(i64, i64)>),
    Cofin {
        exc: std::collections::BTreeSet<i64>,
        width: i64,
    },
}

impl Extents {
    /// Whether no extent matches (a cofinite set always has matches).
    const fn is_empty(&self) -> bool {
        matches!(self, Self::Fin(list) if list.is_empty())
    }
}

/// Combine the two operand extents of `L <n> R`: the result spans `[lo_L, hi_R]` wherever `R`
/// starts exactly `n` past `L`'s end. A cofinite operand contributes its width-`w` extent at
/// every non-excluded position, so the join stays finite unless both sides are cofinite.
fn phrase_extents(n: i64, left: Extents, right: Extents) -> Extents {
    match (left, right) {
        (Extents::Fin(ls), Extents::Fin(rs)) => {
            let mut out = Vec::new();
            for &(llo, lhi) in &ls {
                for &(rlo, rhi) in &rs {
                    if rlo - lhi == n {
                        out.push((llo, rhi));
                    }
                }
            }
            out.sort_unstable();
            out.dedup();
            Extents::Fin(out)
        },
        (Extents::Fin(ls), Extents::Cofin { exc, width }) => Extents::Fin(
            ls.into_iter()
                .map(|(llo, lhi)| (llo, lhi + n + width))
                .filter(|&(_, hi)| !exc.contains(&hi))
                .collect(),
        ),
        (Extents::Cofin { exc, width }, Extents::Fin(rs)) => Extents::Fin(
            rs.into_iter()
                .filter(|&(rlo, _)| !exc.contains(&(rlo - n)))
                .map(|(rlo, rhi)| (rlo - n - width, rhi))
                .collect(),
        ),
        (Extents::Cofin { exc: le, width: lw }, Extents::Cofin { exc: re, width: rw }) => {
            let mut exc = re;
            for e in le {
                exc.insert(e + n + rw);
            }
            Extents::Cofin {
                exc,
                width: lw + n + rw,
            }
        },
    }
}

/// The result of dictionary-normalizing one query node: a kept node carrying the extra phrase
/// distance that dropped-stopword neighbors contribute at each edge (`lpad`, `rpad`), or a
/// fully-dropped node with the total span it covered.
enum Normalized {
    Kept(TsQuery, u32, u32),
    Dropped(u32),
}

/// A parsed `tsquery`: the boolean/phrase structure over lexemes.
///
/// A chain of one operator (`a & b & c`, `a <-> b <2> c`) is one node over all its operands,
/// however long it is written. The tree is then only as deep as the query is nested (its `!`s, and
/// a group under an operator of another kind), which the parser bounds by [`MAX_TSQUERY_DEPTH`],
/// so a walk over it never recurses further than that, whatever the query's size. A chain's
/// operands combine from left to right, as the chain written without parentheses groups.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TsQuery {
    Lexeme(String),
    Not(Box<Self>),
    /// `a & b & ...`: at least two operands.
    And(Vec<Self>),
    /// `a | b | ...`: at least two operands.
    Or(Vec<Self>),
    /// `first <n> next <m> ...`: the first operand, then each further operand with the distance
    /// before it, which it starts exactly that many positions past the end of what precedes it
    /// (`<->` is `<1>`).
    Phrase(Box<Self>, Vec<(u32, Self)>),
}

/// How deeply a `tsquery` may nest: the `!`s and parenthesized groups on the way from the whole
/// query down to a lexeme. A chain of one operator counts as one level however long it is. The
/// reference engine's own ceiling on nested `!` is lower still; a deeper query is refused with
/// `54001` rather than walked.
const MAX_TSQUERY_DEPTH: usize = 100;

/// A parsed `tsquery` with its nesting depth, which every operator that joins two queries carries
/// forward so the depth is known without walking the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Parsed {
    query: TsQuery,
    /// A lexeme is 0; an operator is one more than its deepest operand, a chain extended by an
    /// operand one more than that operand at least.
    depth: usize,
}

impl Parsed {
    /// Refuse a query nested deeper than [`MAX_TSQUERY_DEPTH`].
    fn bounded(self) -> Result<Self, Error> {
        if self.depth > MAX_TSQUERY_DEPTH {
            return Err(Error::ValueNestingTooDeep {
                what: "tsquery",
                limit: MAX_TSQUERY_DEPTH,
            });
        }
        Ok(self)
    }

    /// `!self`.
    fn negated(self) -> Result<Self, Error> {
        Self {
            query: TsQuery::Not(Box::new(self.query)),
            depth: self.depth + 1,
        }
        .bounded()
    }
}

/// A binary `tsquery` operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    Or,
    And,
    /// `<N>` (`<->` is `<1>`).
    Phrase(u32),
}

impl Operator {
    /// Binding strength: `|` loosest, then `&`, then `<->`.
    const fn precedence(self) -> u8 {
        match self {
            Self::Or => 1,
            Self::And => 2,
            Self::Phrase(_) => 3,
        }
    }

    /// `left <op> right`. When `left` is already a chain of this operator the operand joins it,
    /// which is what the chain written left to right means; a group under another operator
    /// nests.
    fn apply(self, left: Parsed, right: Parsed) -> Result<Parsed, Error> {
        let extends = matches!(
            (self, &left.query),
            (Self::And, TsQuery::And(_))
                | (Self::Or, TsQuery::Or(_))
                | (Self::Phrase(_), TsQuery::Phrase(..))
        );
        let depth = if extends {
            left.depth.max(right.depth + 1)
        } else {
            left.depth.max(right.depth) + 1
        };
        Parsed {
            query: TsQuery::chained(self, left.query, right.query),
            depth,
        }
        .bounded()
    }
}

impl TsQuery {
    /// `left <operator> right`: `right` joins the chain `left` already is of this operator, as the
    /// chain written left to right means; any other `left` becomes the first operand of a new one.
    fn chained(operator: Operator, left: Self, right: Self) -> Self {
        match (operator, left) {
            (Operator::And, Self::And(mut operands)) => {
                operands.push(right);
                Self::And(operands)
            },
            (Operator::Or, Self::Or(mut operands)) => {
                operands.push(right);
                Self::Or(operands)
            },
            (Operator::Phrase(distance), Self::Phrase(first, mut rest)) => {
                rest.push((distance, right));
                Self::Phrase(first, rest)
            },
            (Operator::And, left) => Self::And(vec![left, right]),
            (Operator::Or, left) => Self::Or(vec![left, right]),
            (Operator::Phrase(distance), left) => {
                Self::Phrase(Box::new(left), vec![(distance, right)])
            },
        }
    }

    /// Binding strength for canonical printing: `|` loosest, then `&`, then `<->`, then
    /// `!`/atoms.
    const fn precedence(&self) -> u8 {
        match self {
            Self::Or(_) => 1,
            Self::And(_) => 2,
            Self::Phrase(..) => 3,
            Self::Not(_) | Self::Lexeme(_) => 4,
        }
    }

    /// Render in the reference engine's canonical form: children parenthesized (with interior spaces, `( 'a' | 'b' )`)
    /// only where precedence requires.
    fn render(&self, out: &mut String) {
        // An operand of an operator binding at `at_least` or looser is parenthesized.
        let operand = |out: &mut String, side: &Self, at_least: u8| {
            if side.precedence() < at_least {
                out.push_str("( ");
                side.render(out);
                out.push_str(" )");
            } else {
                side.render(out);
            }
        };
        match self {
            Self::Lexeme(lexeme) => out.push_str(&quote_lexeme(lexeme)),
            Self::Not(inner) => {
                out.push('!');
                operand(out, inner, 4);
            },
            Self::Phrase(first, rest) => {
                operand(out, first, 3);
                for (distance, side) in rest {
                    if *distance == 1 {
                        out.push_str(" <-> ");
                    } else {
                        out.push_str(" <");
                        out.push_str(&distance.to_string());
                        out.push_str("> ");
                    }
                    // The reference form keeps a nested right-hand phrase parenthesized
                    // (`'a' <-> ( 'b' <-> 'c' )`), so a later operand needs parens at equal
                    // precedence too.
                    operand(out, side, 4);
                }
            },
            Self::And(operands) | Self::Or(operands) => {
                let (my_prec, op) = if matches!(self, Self::And(_)) {
                    (2, " & ")
                } else {
                    (1, " | ")
                };
                for (i, side) in operands.iter().enumerate() {
                    if i > 0 {
                        out.push_str(op);
                    }
                    operand(out, side, my_prec);
                }
            },
        }
    }

    /// Whether the query matches `doc` — set membership for the boolean operators, position
    /// arithmetic (via [`Self::extents`]) as soon as a phrase operator is involved.
    fn matches(&self, doc: &DocMap<'_>) -> bool {
        match self {
            Self::Lexeme(lexeme) => doc.contains_key(lexeme.as_str()),
            Self::Not(inner) => !inner.matches(doc),
            Self::And(operands) => operands.iter().all(|side| side.matches(doc)),
            Self::Or(operands) => operands.iter().any(|side| side.matches(doc)),
            Self::Phrase(..) => !self.extents(doc).is_empty(),
        }
    }

    /// The `[lo, hi]` position extents at which this node matches `doc`, for phrase evaluation.
    ///
    /// A lexeme matches at `[p, p]` for each stored position (a position-less lexeme has no
    /// extents, so a phrase never matches a stripped document — like the reference engine);
    /// `L <n> R` matches at `[lo_L, hi_R]` wherever `R` starts exactly `n` past `L`'s end; `!x`
    /// matches at every position `x` does not end at — a cofinite set, including positions
    /// outside the document, which is how `'b' @@ !'a' <-> 'b'` holds; `&` keeps the extents
    /// common to both sides, `|` either side's.
    fn extents(&self, doc: &DocMap<'_>) -> Extents {
        match self {
            Self::Lexeme(lexeme) => {
                Extents::Fin(doc.get(lexeme.as_str()).map_or_else(Vec::new, |positions| {
                    positions
                        .iter()
                        .map(|wp| (i64::from(wp.pos), i64::from(wp.pos)))
                        .collect()
                }))
            },
            Self::Not(inner) => match inner.extents(doc) {
                Extents::Fin(list) => Extents::Cofin {
                    exc: list.into_iter().map(|(_, hi)| hi).collect(),
                    width: 0,
                },
                Extents::Cofin { exc, .. } => {
                    Extents::Fin(exc.into_iter().map(|p| (p, p)).collect())
                },
            },
            // A chain combines its operands' extents left to right, each with the next.
            Self::And(operands) => operands
                .iter()
                .map(|side| side.extents(doc))
                .reduce(and_extents)
                .unwrap_or_else(|| Extents::Fin(Vec::new())),
            Self::Or(operands) => operands
                .iter()
                .map(|side| side.extents(doc))
                .reduce(or_extents)
                .unwrap_or_else(|| Extents::Fin(Vec::new())),
            Self::Phrase(first, rest) => {
                rest.iter()
                    .fold(first.extents(doc), |left, (distance, side)| {
                        phrase_extents(i64::from(*distance), left, side.extents(doc))
                    })
            },
        }
    }

    /// Normalize every lexeme under `config`, eliding dropped stopwords the way the reference
    /// engine does: an elided operand of `&`/`|` collapses the node to its other side, an elided
    /// `!` argument drops the negation, and an elided phrase operand folds the span it covered
    /// into the surrounding distances (`supernovae <-> the <-> stars` -> `'supernova' <2>
    /// 'star'`). A fully-elided query is [`Normalized::Dropped`] (the empty query).
    fn normalize(self, config: Config) -> Normalized {
        match self {
            Self::Lexeme(lexeme) => normalize_lexeme(config, &lexeme)
                .map_or(Normalized::Dropped(0), |kept| {
                    Normalized::Kept(Self::Lexeme(kept), 0, 0)
                }),
            Self::Not(inner) => match inner.normalize(config) {
                Normalized::Kept(q, lpad, rpad) => {
                    Normalized::Kept(Self::Not(Box::new(q)), lpad, rpad)
                },
                dropped @ Normalized::Dropped(_) => dropped,
            },
            // A chain normalizes left to right, each operand combined with what the ones before
            // it came to.
            Self::And(operands) => Self::normalize_chain(operands, config, Operator::And),
            Self::Or(operands) => Self::normalize_chain(operands, config, Operator::Or),
            Self::Phrase(first, rest) => {
                rest.into_iter()
                    .fold(first.normalize(config), |left, (distance, side)| {
                        Self::normalize_phrase(left, distance, side.normalize(config))
                    })
            },
        }
    }

    /// Normalize the operands of a `&`/`|` chain and combine them left to right (see
    /// [`Self::normalize_bool`]).
    fn normalize_chain(operands: Vec<Self>, config: Config, operator: Operator) -> Normalized {
        operands
            .into_iter()
            .map(|operand| operand.normalize(config))
            .reduce(|left, right| Self::normalize_bool(left, right, operator))
            .unwrap_or(Normalized::Dropped(0))
    }

    /// Combine the normalized operands of `left <distance> right`: both kept joins them at the
    /// distance widened by the dropped neighbors at the inner edges, one kept carries the dropped
    /// span into its outer pad, both dropped adds up the span.
    fn normalize_phrase(left: Normalized, distance: u32, right: Normalized) -> Normalized {
        match (left, right) {
            (Normalized::Kept(l, ll, lr), Normalized::Kept(r, rl, rr)) => {
                let d = distance
                    .saturating_add(lr)
                    .saturating_add(rl)
                    .min(MAXENTRYPOS);
                Normalized::Kept(Self::chained(Operator::Phrase(d), l, r), ll, rr)
            },
            (Normalized::Kept(l, ll, lr), Normalized::Dropped(w)) => {
                Normalized::Kept(l, ll, lr.saturating_add(distance).saturating_add(w))
            },
            (Normalized::Dropped(w), Normalized::Kept(r, rl, rr)) => {
                Normalized::Kept(r, w.saturating_add(distance).saturating_add(rl), rr)
            },
            (Normalized::Dropped(a), Normalized::Dropped(b)) => {
                Normalized::Dropped(a.saturating_add(distance).saturating_add(b))
            },
        }
    }

    /// Combine two normalized `&`/`|` operands: both kept rebuilds the node (edge pads reset — a
    /// phrase distance never crosses a boolean operator), one kept collapses to that side (its
    /// own pads intact), both dropped stays dropped.
    fn normalize_bool(left: Normalized, right: Normalized, operator: Operator) -> Normalized {
        match (left, right) {
            (Normalized::Kept(l, ..), Normalized::Kept(r, ..)) => {
                Normalized::Kept(Self::chained(operator, l, r), 0, 0)
            },
            (kept @ Normalized::Kept(..), Normalized::Dropped(_))
            | (Normalized::Dropped(_), kept @ Normalized::Kept(..)) => kept,
            (Normalized::Dropped(_), Normalized::Dropped(_)) => Normalized::Dropped(0),
        }
    }
}

/// The extents at which `left & right` matches: those common to both sides (a cofinite side
/// excludes its end positions from the other; two cofinite sides exclude both sets).
fn and_extents(left: Extents, right: Extents) -> Extents {
    match (left, right) {
        (Extents::Fin(a), Extents::Fin(b)) => {
            let keep: std::collections::BTreeSet<(i64, i64)> = b.into_iter().collect();
            Extents::Fin(
                a.into_iter()
                    .filter(|extent| keep.contains(extent))
                    .collect(),
            )
        },
        (Extents::Fin(a), Extents::Cofin { exc, .. })
        | (Extents::Cofin { exc, .. }, Extents::Fin(a)) => Extents::Fin(
            a.into_iter()
                .filter(|&(_, hi)| !exc.contains(&hi))
                .collect(),
        ),
        (Extents::Cofin { exc: a, width }, Extents::Cofin { exc: b, .. }) => Extents::Cofin {
            exc: a.union(&b).copied().collect(),
            width,
        },
    }
}

/// The extents at which `left | right` matches: either side's (a cofinite side stays cofinite,
/// less the positions the other side ends at; two cofinite sides exclude only what both do).
fn or_extents(left: Extents, right: Extents) -> Extents {
    match (left, right) {
        (Extents::Fin(mut a), Extents::Fin(b)) => {
            a.extend(b);
            a.sort_unstable();
            a.dedup();
            Extents::Fin(a)
        },
        (Extents::Fin(a), Extents::Cofin { exc, width })
        | (Extents::Cofin { exc, width }, Extents::Fin(a)) => {
            let ends: std::collections::BTreeSet<i64> = a.iter().map(|&(_, hi)| hi).collect();
            Extents::Cofin {
                exc: exc.into_iter().filter(|p| !ends.contains(p)).collect(),
                width,
            }
        },
        (Extents::Cofin { exc: a, width }, Extents::Cofin { exc: b, .. }) => Extents::Cofin {
            exc: a.intersection(&b).copied().collect(),
            width,
        },
    }
}

/// A token of the `tsquery` input grammar.
enum QueryToken {
    Lexeme(String),
    And,
    Or,
    Not,
    Open,
    Close,
    /// `<->` (distance 1) or `<N>`.
    Phrase(u32),
}

/// Lex a `tsquery` input: `&`/`|`/`!`/parens, the `<->`/`<N>` phrase operators, `'...'` quoted
/// lexemes (with `''` escapes), and bare words (alphanumeric runs). `:...` weight suffixes are
/// rejected loudly (follow-up).
///
/// `lowercase` case-folds each lexeme (the dictionary path, used by `to_tsquery`); when `false` the
/// lexemes are kept verbatim, as the bare `'…'::tsquery` literal cast keeps them.
fn lex_tsquery(input: &str, lowercase: bool) -> Result<Vec<QueryToken>, Error> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            c if c.is_whitespace() => {
                chars.next();
            },
            '&' => {
                chars.next();
                tokens.push(QueryToken::And);
            },
            '|' => {
                chars.next();
                tokens.push(QueryToken::Or);
            },
            '!' => {
                chars.next();
                tokens.push(QueryToken::Not);
            },
            '(' => {
                chars.next();
                tokens.push(QueryToken::Open);
            },
            ')' => {
                chars.next();
                tokens.push(QueryToken::Close);
            },
            '<' => {
                chars.next();
                tokens.push(QueryToken::Phrase(lex_phrase_distance(&mut chars, input)?));
            },
            ':' => {
                return Err(Error::Unsupported(
                    "tsquery weight/prefix suffix `:` is not implemented (follow-up)".to_owned(),
                ));
            },
            '\'' => {
                chars.next();
                let mut lexeme = String::new();
                loop {
                    match chars.next() {
                        Some('\'') => {
                            if chars.peek() == Some(&'\'') {
                                chars.next();
                                lexeme.push('\'');
                            } else {
                                break;
                            }
                        },
                        Some(c) => lexeme.push(c),
                        None => return Err(syntax_error(input)),
                    }
                }
                if lexeme.is_empty() {
                    return Err(syntax_error(input));
                }
                tokens.push(QueryToken::Lexeme(if lowercase {
                    lexeme.to_lowercase()
                } else {
                    lexeme
                }));
            },
            c if c.is_alphanumeric() => {
                let mut lexeme = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_alphanumeric() {
                        lexeme.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(QueryToken::Lexeme(if lowercase {
                    lexeme.to_lowercase()
                } else {
                    lexeme
                }));
            },
            _ => return Err(syntax_error(input)),
        }
    }
    Ok(tokens)
}

/// Lex the tail of a phrase operator after its `<`: `->` is distance 1, a digit run its value
/// (at most 16384, the reference engine's ceiling — beyond it is its `22023`); anything else is
/// a `42601` syntax error.
fn lex_phrase_distance(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    input: &str,
) -> Result<u32, Error> {
    let distance = if chars.peek() == Some(&'-') {
        chars.next();
        1
    } else {
        let mut digits = String::new();
        while let Some(&d) = chars.peek() {
            if d.is_ascii_digit() {
                digits.push(d);
                chars.next();
            } else {
                break;
            }
        }
        if digits.is_empty() {
            return Err(syntax_error(input));
        }
        digits
            .parse::<u32>()
            .ok()
            .filter(|&n| n <= MAXENTRYPOS)
            .ok_or_else(phrase_distance_error)?
    };
    if chars.next() == Some('>') {
        Ok(distance)
    } else {
        Err(syntax_error(input))
    }
}

/// What the `tsquery` parser has read but not yet resolved: an operator waiting for its right
/// operand (or, for `!`, its operand), and an open parenthesis waiting for its close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waiting {
    Open,
    Not,
    Binary(Operator),
}

/// Parse a `tsquery` from its input (or canonical) text form into its AST, case-folding each lexeme
/// (the dictionary path shared by `to_tsquery` and `@@`).
fn parse_tsquery_ast(input: &str) -> Result<Parsed, Error> {
    parse_tsquery_with_case(input, true)
}

/// Parse a `tsquery`, choosing whether the lexemes are case-folded (`to_tsquery`) or kept verbatim
/// (the `'…'::tsquery` literal cast), with the reference engine's precedence `|` < `&` < `<->` <
/// `!`, the binary operators grouping left to right.
///
/// The parser keeps its own stacks of operands and of waiting operators instead of recursing, so
/// the text's nesting (parentheses, `!`s) costs no stack of this process; a parenthesized lexeme
/// is accepted however many parentheses enclose it. The tree it builds is bounded by
/// [`MAX_TSQUERY_DEPTH`] (`54001` beyond it), which bounds every later walk over the query.
fn parse_tsquery_with_case(input: &str, lowercase: bool) -> Result<Parsed, Error> {
    let tokens = lex_tsquery(input, lowercase)?;
    let mut operands: Vec<Parsed> = Vec::new();
    let mut waiting: Vec<Waiting> = Vec::new();
    // Whether an operand must come next (at the start, after an operator or an open
    // parenthesis); else an operator or a close parenthesis.
    let mut need_operand = true;
    // Resolve the waiting operator `op` over the operands read so far.
    let resolve = |op: Waiting, operands: &mut Vec<Parsed>| -> Result<(), Error> {
        let right = operands.pop().ok_or_else(|| syntax_error(input))?;
        let resolved = match op {
            Waiting::Not => right.negated()?,
            Waiting::Binary(operator) => {
                let left = operands.pop().ok_or_else(|| syntax_error(input))?;
                operator.apply(left, right)?
            },
            Waiting::Open => return Err(syntax_error(input)),
        };
        operands.push(resolved);
        Ok(())
    };
    for token in tokens {
        match token {
            QueryToken::Lexeme(lexeme) if need_operand => {
                operands.push(Parsed {
                    query: TsQuery::Lexeme(lexeme),
                    depth: 0,
                });
                need_operand = false;
            },
            QueryToken::Not if need_operand => waiting.push(Waiting::Not),
            QueryToken::Open if need_operand => waiting.push(Waiting::Open),
            QueryToken::Close if !need_operand => loop {
                match waiting.pop() {
                    Some(Waiting::Open) => break,
                    Some(op) => resolve(op, &mut operands)?,
                    None => return Err(syntax_error(input)),
                }
            },
            QueryToken::And | QueryToken::Or | QueryToken::Phrase(_) if !need_operand => {
                let operator = match token {
                    QueryToken::And => Operator::And,
                    QueryToken::Or => Operator::Or,
                    QueryToken::Phrase(distance) => Operator::Phrase(distance),
                    _ => return Err(syntax_error(input)),
                };
                // The operators read before bind at least as tightly (or are `!`): they take
                // their operands first, which groups a chain left to right.
                while let Some(&op) = waiting.last() {
                    let binds_first = match op {
                        Waiting::Open => false,
                        Waiting::Not => true,
                        Waiting::Binary(before) => before.precedence() >= operator.precedence(),
                    };
                    if !binds_first {
                        break;
                    }
                    waiting.pop();
                    resolve(op, &mut operands)?;
                }
                waiting.push(Waiting::Binary(operator));
                need_operand = true;
            },
            _ => return Err(syntax_error(input)),
        }
    }
    if need_operand {
        return Err(syntax_error(input));
    }
    while let Some(op) = waiting.pop() {
        resolve(op, &mut operands)?;
    }
    match (operands.pop(), operands.is_empty()) {
        (Some(parsed), true) => Ok(parsed),
        _ => Err(syntax_error(input)),
    }
}

/// Validate and canonicalize a `tsquery` literal — the `'…'::tsquery` cast.
///
/// Unlike [`to_tsquery`] it applies no dictionary: lexemes are neither stemmed nor stopword-elided
/// nor case-folded, only the boolean structure is parsed and re-rendered in canonical form
/// (parenthesized only where precedence requires). A malformed query is a loud `42601` syntax error.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed query, or [`Error::Unsupported`] for the
/// unimplemented weight operators.
pub fn parse_tsquery(input: &str) -> Result<String, Error> {
    let mut out = String::new();
    parse_tsquery_with_case(input, false)?
        .query
        .render(&mut out);
    Ok(out)
}

/// `to_tsquery(config, text)` — parse a boolean lexeme query into the reference engine's canonical text form.
///
/// The grammar is `&`/`|`/`!`/`<->`/`<N>`/parens over quoted or bare lexemes. Under `english`
/// each lexeme is
/// stemmed and stopwords are elided from the boolean structure (`'the & fat'` -> `'fat'`); a query
/// left empty by elision yields the empty query, which matches nothing — like the reference engine.
///
/// # Errors
/// [`Error::Unsupported`] for an unimplemented configuration or a weight operator;
/// a `42601`-coded [`Error::Coded`] for a malformed query (like the reference engine's `syntax error in tsquery`).
pub fn to_tsquery(config: &str, text: &str) -> Result<String, Error> {
    let config = check_config(config)?;
    let Normalized::Kept(query, ..) = parse_tsquery_ast(text)?.query.normalize(config) else {
        return Ok(String::new());
    };
    let mut out = String::new();
    query.render(&mut out);
    Ok(out)
}

/// `plainto_tsquery(config, text)` — tokenize plain text and AND the lexemes together.
///
/// Operators in the input are plain text, not syntax (`a & b` means the three lexemes `a`, `&`
/// dropped, `b`). Under `english` the lexemes are stemmed and stopwords dropped. Empty input (or
/// all-stopword input) yields the empty query, which matches nothing — like the reference engine.
///
/// # Errors
/// [`Error::Unsupported`] for an unimplemented configuration.
pub fn plainto_tsquery(config: &str, text: &str) -> Result<String, Error> {
    let config = check_config(config)?;
    let mut out = String::new();
    for (token, _) in tokenize_simple(text) {
        let Some(lexeme) = normalize_lexeme(config, &token) else {
            continue;
        };
        if !out.is_empty() {
            out.push_str(" & ");
        }
        out.push_str(&quote_lexeme(&lexeme));
    }
    Ok(out)
}

/// `phraseto_tsquery(config, text)` — plain text into a position-mirroring phrase query.
///
/// The lexemes are chained with phrase operators whose distances mirror the token positions, so
/// the query matches the words in that exact arrangement. A dropped stopword widens the gap:
/// `phraseto_tsquery('english', 'The Cat and the Rat')` -> `'cat' <3> 'rat'`. Empty (or
/// all-stopword) input yields the empty query.
///
/// # Errors
/// [`Error::Unsupported`] for an unimplemented configuration.
pub fn phraseto_tsquery(config: &str, text: &str) -> Result<String, Error> {
    let config = check_config(config)?;
    let mut query: Option<(TsQuery, u32)> = None;
    for (token, position) in tokenize_simple(text) {
        let Some(lexeme) = normalize_lexeme(config, &token) else {
            continue; // a stopword: dropped, but the position gap it leaves still counts
        };
        let node = TsQuery::Lexeme(lexeme);
        // One phrase chain over every word, however many: the query is two levels deep.
        query = Some(match query {
            None => (node, position),
            Some((chain, last)) => (
                TsQuery::chained(Operator::Phrase(position.saturating_sub(last)), chain, node),
                position,
            ),
        });
    }
    let query = query.map(|(chain, _)| chain);
    Ok(render_or_empty(query.as_ref()))
}

/// `tsquery_phrase(a, b[, distance])` and the `tsquery <-> tsquery` operator — join two queries
/// with a phrase operator at `distance` (default 1); an empty operand is the identity (the other
/// side alone).
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed operand, [`Error::Unsupported`] for an
/// unimplemented weight suffix, or a `22023`-coded [`Error::Coded`] for a distance outside
/// `0..=16384`.
pub fn tsquery_phrase(left: &str, right: &str, distance: i64) -> Result<String, Error> {
    let distance = u32::try_from(distance)
        .ok()
        .filter(|&n| n <= MAXENTRYPOS)
        .ok_or_else(phrase_distance_error)?;
    let joined = match (parse_tsquery_operand(left)?, parse_tsquery_operand(right)?) {
        (Some(l), Some(r)) => Some(Operator::Phrase(distance).apply(l, r)?),
        (one, other) => one.or(other),
    };
    Ok(render_or_empty(joined.as_ref().map(|parsed| &parsed.query)))
}

/// The `@@` match: does `tsvector` (text form) satisfy `tsquery` (text form)?
///
/// An empty query matches nothing; an empty tsvector can still satisfy a negated query
/// (`!'x'`), like the reference engine. Phrase operators (`<->`/`<N>`) match on the stored
/// positions, so a stripped (position-less) document never satisfies a phrase.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed tsvector/tsquery, or [`Error::Unsupported`]
/// for the unimplemented weight forms.
pub fn ts_match(tsvector: &str, tsquery: &str) -> Result<bool, Error> {
    if tsquery.trim().is_empty() {
        return Ok(false);
    }
    let entries = parse_tsvector_entries(tsvector)?;
    let query = parse_tsquery_ast(tsquery)?;
    Ok(query.query.matches(&build_map(&entries)))
}

// ===== Relevance ranking: `ts_rank` / `ts_rank_cd` =====
//
// Both rankers reproduce the reference engine's published algorithms (the `ts_rank` term-frequency score and the
// `ts_rank_cd` cover-density score) from their public description — no third-party or the reference
// engine's source is reused. `ts_rank`/`ts_rank_cd` return `real` (float4), so the arithmetic runs in `f32` (with the
// same `f64` intermediates the reference engine's C uses) to keep the result bit-for-bit comparable; the caller
// renders it as the shortest float4 decimal, matching the reference engine's output.

/// The weight of each weight class (`D`/`C`/`B`/`A`, numbered 0..=3).
pub type Weights = [f32; 4];

/// The weights used unless a `{D, C, B, A}` array is given: `{0.1, 0.2, 0.4, 1.0}`.
pub const DEFAULT_WEIGHTS: Weights = [0.1, 0.2, 0.4, 1.0];

/// The weight of `class` (0..=3) in `weights`.
fn class_weight(weights: &Weights, class: u8) -> f32 {
    weights.get(usize::from(class)).copied().unwrap_or(0.0)
}

/// The weights a `{D, C, B, A}` array gives: its first four elements, a negative one standing for
/// the default weight of its class.
///
/// # Errors
/// `2202E` for an array of fewer than four elements, `22004` for a `NULL` among the four, and
/// `22023` for a weight above 1.
pub fn weights_from(array: &[Option<f64>]) -> Result<Weights, Error> {
    let coded = |message: &str, sqlstate: &'static str| Error::Coded {
        message: message.to_owned(),
        sqlstate,
    };
    if array.len() < 4 {
        return Err(coded("array of weight is too short", "2202E"));
    }
    let mut weights = DEFAULT_WEIGHTS;
    for (slot, value) in weights.iter_mut().zip(array) {
        let Some(value) = *value else {
            return Err(coded("array of weight must not contain nulls", "22004"));
        };
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a weight is a real (float4), as the array holds it"
        )]
        let value = value as f32;
        if value >= 0.0 {
            *slot = value;
        }
        if *slot > 1.0 {
            return Err(coded("weight out of range", "22023"));
        }
    }
    Ok(weights)
}

/// Map a `tsvector` weight letter to its class number (0..=3), defaulting to `D` (0).
const fn weight_class(letter: char) -> u8 {
    match letter {
        'A' | 'a' => 3,
        'B' | 'b' => 2,
        'C' | 'c' => 1,
        _ => 0,
    }
}

/// One past the largest representable position; the stand-in distance the reference engine uses when two occurrences
/// share a position.
const MAXENTRYPOS: u32 = MAX_POSITION + 1;

/// The single position-0, `D`-weight occurrence a position-less operand contributes to a rank
/// (the reference engine's `POSNULL`, shared by the OR and AND paths).
const POSNULL: [WordPos; 1] = [WordPos { pos: 0, weight: 0 }];

/// The reference engine's word-distance weighting for the AND (proximity) score: adjacent
/// occurrences score near 1 and the value decays logistically with the gap, `1 / (1.005 +
/// 0.05·e^(d/1.5 − 2))`, bottoming out at essentially nothing past 100 positions. (An earlier
/// `1/d²` stand-in diverged from the reference engine by ~4.6× at distance 9; a differential test
/// pinned this form: adjacent 0.09910322, distance-2 0.098500855, distance-9 0.05174401.)
#[allow(
    clippy::suboptimal_flops,
    reason = "the fused multiply-add would change the double rounding versus the reference engine's separate \
              multiply and add, breaking float4 parity"
)]
fn word_distance(dist: u32) -> f32 {
    if dist > 100 {
        return 1e-30;
    }
    (1.0 / (1.005 + 0.05 * (f64::from(dist) / 1.5 - 2.0).exp())) as f32
}

/// One occurrence of a lexeme in a `tsvector`: its position (1-based, clamped to [`MAX_POSITION`])
/// and weight class.
#[derive(Clone, Copy)]
struct WordPos {
    pos: u32,
    weight: u8,
}

/// A parsed `tsvector` entry: the lexeme and its positions in stored (ascending) order. A lexeme
/// with no position list has an empty vector.
struct TsvEntry {
    lexeme: String,
    positions: Vec<WordPos>,
}

/// A lexeme lookup over a parsed `tsvector`: lexeme -> its positions.
type DocMap<'a> = std::collections::HashMap<&'a str, &'a [WordPos]>;

/// Parse a `tsvector` text form into its entries, keeping positions and weights. Accepts the
/// canonical quoted form and bare lexemes; a `:positions` list is `<number><weight?>` items
/// separated by commas.
fn parse_tsvector_entries(input: &str) -> Result<Vec<TsvEntry>, Error> {
    let bad = || Error::Coded {
        message: format!("syntax error in tsvector: {input:?}"),
        sqlstate: "42601",
    };
    let mut entries = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut lexeme = String::new();
        if c == '\'' {
            chars.next();
            loop {
                match chars.next() {
                    Some('\'') => {
                        if chars.peek() == Some(&'\'') {
                            chars.next();
                            lexeme.push('\'');
                        } else {
                            break;
                        }
                    },
                    Some(ch) => lexeme.push(ch),
                    None => return Err(bad()),
                }
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() || ch == ':' || ch == '\'' {
                    break;
                }
                lexeme.push(ch);
                chars.next();
            }
        }
        if lexeme.is_empty() {
            return Err(bad());
        }
        let mut positions = Vec::new();
        if chars.peek() == Some(&':') {
            chars.next();
            let mut any = false;
            loop {
                let mut num: u32 = 0;
                let mut have_digit = false;
                while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                    have_digit = true;
                    num = num.saturating_mul(10).saturating_add(d);
                    chars.next();
                }
                let wclass = match chars.peek().copied() {
                    Some(ch @ ('A'..='D' | 'a'..='d')) => {
                        chars.next();
                        weight_class(ch)
                    },
                    _ => 0,
                };
                if chars.peek() == Some(&'*') {
                    chars.next();
                }
                if have_digit {
                    any = true;
                    positions.push(WordPos {
                        pos: num.min(MAX_POSITION),
                        weight: wclass,
                    });
                }
                if chars.peek() == Some(&',') {
                    chars.next();
                } else {
                    break;
                }
            }
            if !any {
                return Err(bad());
            }
        }
        entries.push(TsvEntry { lexeme, positions });
    }
    Ok(entries)
}

/// The count of words in a `tsvector`: the sum of each entry's position count, treating a
/// position-less entry as one word (the reference engine's `cnt_length`).
fn cnt_length(entries: &[TsvEntry]) -> i32 {
    entries
        .iter()
        .map(|e| i32::try_from(e.positions.len()).unwrap_or(i32::MAX).max(1))
        .sum()
}

/// Build the lexeme lookup for the entries.
fn build_map(entries: &[TsvEntry]) -> DocMap<'_> {
    entries
        .iter()
        .map(|e| (e.lexeme.as_str(), e.positions.as_slice()))
        .collect()
}

/// Collect the query's operand lexemes (deduplicated). Operands under `!` are included — the reference engine's rank
/// counts every operand regardless of negation.
fn collect_operands(q: &TsQuery, out: &mut std::collections::BTreeSet<String>) {
    match q {
        TsQuery::Lexeme(l) => {
            out.insert(l.clone());
        },
        TsQuery::Not(inner) => collect_operands(inner, out),
        TsQuery::And(operands) | TsQuery::Or(operands) => {
            for operand in operands {
                collect_operands(operand, out);
            }
        },
        TsQuery::Phrase(first, rest) => {
            collect_operands(first, out);
            for (_, operand) in rest {
                collect_operands(operand, out);
            }
        },
    }
}

/// The `ts_rank` score for a query with no top-level `&`/phrase: the average over operands of a
/// per-operand term-frequency contribution (dominated by the highest-weighted occurrence, with a
/// diminishing bonus for repeats).
#[allow(
    clippy::cast_precision_loss,
    reason = "positions and operand counts are small; the float4 score is defined in these widths"
)]
fn calc_rank_or(map: &DocMap<'_>, operands: &[String], weights: &Weights) -> f32 {
    let mut res: f32 = 0.0;
    for op in operands {
        let posvec: &[WordPos] = match map.get(op.as_str()).copied() {
            None => continue,
            Some([]) => &POSNULL,
            Some(p) => p,
        };
        let mut resj: f32 = 0.0;
        let mut wjm: f32 = -1.0;
        let mut jm: usize = 0;
        for (j, wp) in posvec.iter().enumerate() {
            let w = class_weight(weights, wp.weight);
            let idx = (j + 1) as f32;
            resj += w / (idx * idx);
            if w > wjm {
                wjm = w;
                jm = j;
            }
        }
        let jmd = (jm + 1) as f32;
        let numer: f32 = wjm + resj - wjm / (jmd * jmd);
        // The `/1.6449…` (limit of sum 1/i^2) and the running total go through `f64`, matching the reference engine's
        // mixed float4/double arithmetic, then round back to float4.
        let term: f64 = f64::from(numer) / 1.644_934_066_85_f64;
        res = (f64::from(res) + term) as f32;
    }
    let size = operands.len();
    if size > 0 {
        res /= size as f32;
    }
    res
}

/// The `ts_rank` score for a query whose top operator is `&`: proximity-weighted, combining every
/// cross-term occurrence pair as `sqrt(w1·w2·word_distance(dist))` via `1 - prod(1 - curw)`.
/// Returns the `-1.0` sentinel when no pair ever combined (e.g. only one operand present) — the
/// caller clamps that to the reference engine's `1e-20` floor.
#[allow(
    clippy::suboptimal_flops,
    reason = "the fused multiply-add would change the double rounding versus the reference engine's separate \
              multiply and subtract, breaking float4 parity"
)]
fn calc_rank_and(map: &DocMap<'_>, operands: &[String], weights: &Weights) -> f32 {
    if operands.len() < 2 {
        return calc_rank_or(map, operands, weights);
    }
    let slots: Vec<Option<(&[WordPos], bool)>> = operands
        .iter()
        .map(|op| match map.get(op.as_str()).copied() {
            None => None,
            Some([]) => Some((&POSNULL[..], true)),
            Some(p) => Some((p, false)),
        })
        .collect();
    let mut res: f32 = -1.0;
    for (i, si) in slots.iter().enumerate() {
        let Some((posi, nulli)) = *si else { continue };
        for sk in slots.iter().take(i) {
            let Some((posk, nullk)) = *sk else { continue };
            for wl in posi {
                for wp in posk {
                    let signed = i64::from(wl.pos) - i64::from(wp.pos);
                    let mut dist = signed.unsigned_abs() as u32;
                    if dist != 0 || nulli || nullk {
                        if dist == 0 {
                            dist = MAXENTRYPOS;
                        }
                        let arg: f32 = class_weight(weights, wl.weight)
                            * class_weight(weights, wp.weight)
                            * word_distance(dist);
                        let curw: f32 = f64::from(arg).sqrt() as f32;
                        res = if res < 0.0 {
                            curw
                        } else {
                            (1.0 - (1.0 - f64::from(res)) * (1.0 - f64::from(curw))) as f32
                        };
                    }
                }
            }
        }
    }
    res
}

/// Apply the ranking normalization bits (shared bit layout; bit 4 `EXTDIST` is `ts_rank_cd` only)
/// to a `ts_rank` score. `log`-based bits use log base 2, matching the reference engine's `ts_rank`.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    reason = "word/lexeme counts are small; the float4 score is defined in these widths"
)]
fn calc_rank(entries: &[TsvEntry], query: &TsQuery, method: i32, weights: &Weights) -> f32 {
    if entries.is_empty() {
        return 0.0;
    }
    let mut ops = std::collections::BTreeSet::new();
    collect_operands(query, &mut ops);
    if ops.is_empty() {
        return 0.0;
    }
    let operands: Vec<String> = ops.into_iter().collect();
    let map = build_map(entries);
    let mut res = if matches!(query, TsQuery::And(..) | TsQuery::Phrase(..)) {
        calc_rank_and(&map, &operands, weights)
    } else {
        calc_rank_or(&map, &operands, weights)
    };
    if res < 0.0 {
        res = 1e-20_f32;
    }
    let clen = cnt_length(entries);
    let size = entries.len() as i32;
    if method & 0x01 != 0 {
        res = (f64::from(res) / (f64::from(clen + 1).ln() / std::f64::consts::LN_2)) as f32;
    }
    if method & 0x02 != 0 && clen > 0 {
        res /= clen as f32;
    }
    if method & 0x08 != 0 {
        res /= size as f32;
    }
    if method & 0x10 != 0 {
        res = (f64::from(res) / (f64::from(size + 1).ln() / std::f64::consts::LN_2)) as f32;
    }
    if method & 0x20 != 0 {
        res /= res + 1.0;
    }
    res
}

/// `ts_rank(tsvector, tsquery [, normalization])` — the term-frequency relevance score as a `real`.
///
/// An empty query (e.g. one that stemming/stopword-elision emptied) or an empty document ranks 0,
/// like the reference engine.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed `tsvector`/`tsquery`, or [`Error::Unsupported`]
/// for an unimplemented `tsquery` weight form.
pub fn ts_rank(tsvector: &str, tsquery: &str, method: i32) -> Result<f32, Error> {
    ts_rank_weighted(&DEFAULT_WEIGHTS, tsvector, tsquery, method)
}

/// [`ts_rank`] with the weight of each weight class given (see [`weights_from`]).
///
/// # Errors
/// As [`ts_rank`].
pub fn ts_rank_weighted(
    weights: &Weights,
    tsvector: &str,
    tsquery: &str,
    method: i32,
) -> Result<f32, Error> {
    if tsquery.trim().is_empty() {
        return Ok(0.0);
    }
    let entries = parse_tsvector_entries(tsvector)?;
    let query = parse_tsquery_ast(tsquery)?;
    Ok(calc_rank(&entries, &query.query, method, weights))
}

/// One matched occurrence in the document representation used by cover-density ranking.
struct DocRep {
    pos: u32,
    weight: u8,
    /// Index into the operand list of the query lexeme this occurrence matched.
    item: usize,
}

/// Build the position-sorted document representation: one entry per (operand, occurrence) pair.
fn get_docrep(map: &DocMap<'_>, operands: &[String]) -> Vec<DocRep> {
    let mut doc = Vec::new();
    for (idx, op) in operands.iter().enumerate() {
        if let Some(positions) = map.get(op.as_str()) {
            if positions.is_empty() {
                doc.push(DocRep {
                    pos: 0,
                    weight: 0,
                    item: idx,
                });
            } else {
                for wp in *positions {
                    doc.push(DocRep {
                        pos: wp.pos,
                        weight: wp.weight,
                        item: idx,
                    });
                }
            }
        }
    }
    doc.sort_by_key(|d| d.pos);
    doc
}

/// Whether the query is satisfied by the operand occurrences seen so far in a candidate cover.
/// `!x` holds while no occurrence of `x` has been seen, so a cover never takes in a word the
/// query excludes; a phrase operator checks the real positions, so a cover only forms where the
/// words actually sit at the phrase distance: `ts_rank_cd('a x b', 'a <-> b')` is 0.
fn cover_eval(q: &TsQuery, present: &std::collections::HashMap<&str, Vec<WordPos>>) -> bool {
    match q {
        TsQuery::Lexeme(l) => present.contains_key(l.as_str()),
        TsQuery::Not(inner) => !cover_eval(inner, present),
        TsQuery::And(operands) => operands.iter().all(|side| cover_eval(side, present)),
        TsQuery::Or(operands) => operands.iter().any(|side| cover_eval(side, present)),
        TsQuery::Phrase(..) => {
            let view: DocMap<'_> = present
                .iter()
                .map(|(lexeme, positions)| (*lexeme, positions.as_slice()))
                .collect();
            !q.extents(&view).is_empty()
        },
    }
}

/// A cover extent: `[begin, end]` index range in the doc representation with position span `[p, q]`.
struct Ext {
    pos: usize,
    p: u32,
    q: u32,
    begin: usize,
    end: usize,
}

/// Advance to the next minimal cover (a shortest run of the document that satisfies the query),
/// returning `false` when none remains. Mirrors the reference engine's `Cover`: extend upward to the first satisfying
/// position, then contract from that top downward to the tightest left edge.
fn next_cover(doc: &[DocRep], operands: &[String], query: &TsQuery, ext: &mut Ext) -> bool {
    loop {
        let mut present: std::collections::HashMap<&str, Vec<WordPos>> =
            std::collections::HashMap::new();
        ext.p = u32::MAX;
        ext.q = 0;
        let mut found = false;
        let mut lastpos = ext.pos;
        let mut i = ext.pos;
        while i < doc.len() {
            let Some(d) = doc.get(i) else { break };
            let Some(name) = operands.get(d.item) else {
                break;
            };
            present.entry(name.as_str()).or_default().push(WordPos {
                pos: d.pos,
                weight: d.weight,
            });
            if cover_eval(query, &present) {
                ext.q = d.pos;
                ext.end = i;
                lastpos = i;
                found = true;
                break;
            }
            i += 1;
        }
        if !found {
            return false;
        }
        present.clear();
        let mut begin = ext.pos;
        let mut j = lastpos;
        loop {
            if let Some((pos, weight, name)) = doc
                .get(j)
                .and_then(|d| operands.get(d.item).map(|n| (d.pos, d.weight, n.as_str())))
            {
                present
                    .entry(name)
                    .or_default()
                    .push(WordPos { pos, weight });
                if cover_eval(query, &present) {
                    ext.p = pos;
                    ext.begin = j;
                    begin = j;
                    break;
                }
            }
            if j == ext.pos {
                break;
            }
            j -= 1;
        }
        if ext.p <= ext.q {
            ext.pos = begin + 1;
            return true;
        }
        ext.pos += 1;
    }
}

/// The `ts_rank_cd` cover-density score: sum over minimal covers of `coverlen / sum(1/weight)`
/// discounted by the noise in the cover, optionally normalized. Bit 1 divides by the natural log of
/// the length plus one and bit 16 by the base-2 log of the count of unique words plus one,
/// matching the reference engine's `ts_rank_cd`.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    reason = "cover lengths, positions, and word counts are small; the score is defined in these widths"
)]
fn calc_rank_cd(entries: &[TsvEntry], query: &TsQuery, method: i32, weights: &Weights) -> f32 {
    if entries.is_empty() {
        return 0.0;
    }
    let mut ops = std::collections::BTreeSet::new();
    collect_operands(query, &mut ops);
    if ops.is_empty() {
        return 0.0;
    }
    let operands: Vec<String> = ops.into_iter().collect();
    let map = build_map(entries);
    let doc = get_docrep(&map, &operands);
    if doc.is_empty() {
        return 0.0;
    }
    let mut wdoc: f64 = 0.0;
    let mut sumdist: f64 = 0.0;
    let mut prev_ext: f64 = 0.0;
    let mut nextent: i32 = 0;
    let mut ext = Ext {
        pos: 0,
        p: 0,
        q: 0,
        begin: 0,
        end: 0,
    };
    while next_cover(&doc, &operands, query, &mut ext) {
        let mut invsum: f64 = 0.0;
        for k in ext.begin..=ext.end {
            if let Some(d) = doc.get(k) {
                invsum += 1.0 / f64::from(class_weight(weights, d.weight));
            }
        }
        let coverlen = (ext.end - ext.begin + 1) as f64;
        let cpos = if invsum > 0.0 { coverlen / invsum } else { 0.0 };
        let span = i64::from(ext.q) - i64::from(ext.p);
        let idxspan = (ext.end - ext.begin) as i64;
        let mut nnoise = span - idxspan;
        if nnoise < 0 {
            nnoise = idxspan / 2;
        }
        wdoc += cpos / ((1 + nnoise) as f64);
        let cur_ext = f64::from(ext.p + ext.q) / 2.0;
        if nextent > 0 && cur_ext > prev_ext {
            sumdist += 1.0 / (cur_ext - prev_ext);
        }
        prev_ext = cur_ext;
        nextent += 1;
    }
    let clen = cnt_length(entries);
    let size = entries.len() as i32;
    if method & 0x01 != 0 && size > 0 {
        wdoc /= f64::from(clen + 1).ln();
    }
    if method & 0x02 != 0 && clen > 0 {
        wdoc /= f64::from(clen);
    }
    if method & 0x04 != 0 && nextent > 0 && sumdist > 0.0 {
        wdoc /= f64::from(nextent) / sumdist;
    }
    if method & 0x08 != 0 && size > 0 {
        wdoc /= f64::from(size);
    }
    if method & 0x10 != 0 && size > 0 {
        wdoc /= f64::from(size + 1).ln() / std::f64::consts::LN_2;
    }
    if method & 0x20 != 0 {
        wdoc /= wdoc + 1.0;
    }
    wdoc as f32
}

/// `ts_rank_cd(tsvector, tsquery [, normalization])` — the cover-density relevance score as a
/// `real`. An empty query or document ranks 0, like the reference engine.
///
/// # Errors
/// A `42601`-coded [`Error::Coded`] for a malformed `tsvector`/`tsquery`, or [`Error::Unsupported`]
/// for an unimplemented `tsquery` weight form.
pub fn ts_rank_cd(tsvector: &str, tsquery: &str, method: i32) -> Result<f32, Error> {
    ts_rank_cd_weighted(&DEFAULT_WEIGHTS, tsvector, tsquery, method)
}

/// [`ts_rank_cd`] with the weight of each weight class given (see [`weights_from`]).
///
/// # Errors
/// As [`ts_rank_cd`].
pub fn ts_rank_cd_weighted(
    weights: &Weights,
    tsvector: &str,
    tsquery: &str,
    method: i32,
) -> Result<f32, Error> {
    if tsquery.trim().is_empty() {
        return Ok(0.0);
    }
    let entries = parse_tsvector_entries(tsvector)?;
    let query = parse_tsquery_ast(tsquery)?;
    Ok(calc_rank_cd(&entries, &query.query, method, weights))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain of one operator is one node however long it is: a query of many thousands of
    /// operands parses, prints, matches, counts and drops without recursing once per operand.
    #[test]
    fn a_long_chain_of_one_operator_is_flat() {
        let n = 20_000;
        for (op, sep) in [("&", " & "), ("|", " | "), ("<->", " <-> ")] {
            let text = std::iter::repeat_n("a", n).collect::<Vec<_>>().join(sep);
            let parsed = parse_tsquery_with_case(&text, false).unwrap();
            assert_eq!(parsed.depth, 1, "{op}");
            assert_eq!(numnode(&text).unwrap(), i32::try_from(2 * n - 1).unwrap());
            let rendered = parse_tsquery(&text).unwrap();
            assert_eq!(rendered.matches(op).count(), n - 1, "{op}");
            // `a` at one position cannot follow itself, so only the phrase chain fails to match.
            assert_eq!(ts_match("'a':1", &text).unwrap(), op != "<->", "{op}");
            // The dictionary path, and the rank functions, walk the same chain.
            assert_eq!(to_tsquery("simple", &text).unwrap(), rendered, "{op}");
            assert!(ts_rank("'a':1 'b':2", &text, 0).unwrap() >= 0.0);
            assert!(ts_rank_cd("'a':1 'b':2", &text, 0).unwrap() >= 0.0);
        }
        // So are the plain-text forms over many words (positions past the last one representable
        // share it, so the later phrase distances are `<0>`).
        let words = std::iter::repeat_n("word", n).collect::<Vec<_>>().join(" ");
        assert_eq!(
            phraseto_tsquery("simple", &words)
                .unwrap()
                .matches(" <")
                .count(),
            n - 1
        );
        assert_eq!(
            plainto_tsquery("simple", &words)
                .unwrap()
                .matches('&')
                .count(),
            n - 1
        );
    }

    /// Parentheses cost the parser no nesting, so a lexeme wrapped in thousands of them is the
    /// lexeme; the operators inside them nest the tree, and past the limit the query is refused
    /// with `54001` rather than walked.
    #[test]
    fn nesting_is_bounded_and_parentheses_are_free() {
        let wrapped = format!("{}a{}", "(".repeat(20_000), ")".repeat(20_000));
        assert_eq!(parse_tsquery(&wrapped).unwrap(), "'a'");
        let not = |n: usize| format!("{}a", "!".repeat(n));
        assert_eq!(
            parse_tsquery(&not(MAX_TSQUERY_DEPTH)).unwrap(),
            format!("{}'a'", "!".repeat(MAX_TSQUERY_DEPTH))
        );
        for text in [
            not(MAX_TSQUERY_DEPTH + 1),
            not(20_000),
            // Alternating operators nest one group under another.
            (0..=MAX_TSQUERY_DEPTH).fold("a".to_owned(), |inner, i| {
                if i % 2 == 0 {
                    format!("a & ({inner})")
                } else {
                    format!("a | ({inner})")
                }
            }),
        ] {
            let err = parse_tsquery(&text).unwrap_err();
            assert_eq!(err.sqlstate(), "54001", "{err}");
            assert!(err.to_string().contains("tsquery nesting"), "{err}");
            assert_eq!(to_tsquery("simple", &text).unwrap_err().sqlstate(), "54001");
            assert_eq!(ts_match("'a':1", &text).unwrap_err().sqlstate(), "54001");
        }
        // The operators that join two queries keep the bound.
        let deepest = not(MAX_TSQUERY_DEPTH);
        assert_eq!(ts_not(&deepest).unwrap_err().sqlstate(), "54001");
        assert_eq!(ts_and(&deepest, "b").unwrap_err().sqlstate(), "54001");
        assert_eq!(ts_and("b", &deepest).unwrap_err().sqlstate(), "54001");
        assert_eq!(
            tsquery_phrase(&deepest, "b", 1).unwrap_err().sqlstate(),
            "54001"
        );
        assert_eq!(
            ts_not(&not(MAX_TSQUERY_DEPTH - 1)).unwrap(),
            deepest.replace('a', "'a'")
        );
    }

    /// The parser without recursion reads every shape the recursive one did, and refuses what it
    /// refused.
    #[test]
    fn the_grammar_is_unchanged() {
        for (input, canonical) in [
            ("a & b | c", "'a' & 'b' | 'c'"),
            ("a | b & c", "'a' | 'b' & 'c'"),
            ("(a | b) & c", "( 'a' | 'b' ) & 'c'"),
            ("a & (b | c)", "'a' & ( 'b' | 'c' )"),
            ("a & (b & c)", "'a' & 'b' & 'c'"),
            ("(a & b) & c", "'a' & 'b' & 'c'"),
            ("!a & b", "!'a' & 'b'"),
            ("!(a | b)", "!( 'a' | 'b' )"),
            ("!!a", "!!'a'"),
            ("a <-> b <-> c", "'a' <-> 'b' <-> 'c'"),
            ("a <-> (b <-> c)", "'a' <-> ( 'b' <-> 'c' )"),
            ("(a <-> b) <2> c", "'a' <-> 'b' <2> 'c'"),
            ("a <-> b & c", "'a' <-> 'b' & 'c'"),
            ("a & b <-> c", "'a' & 'b' <-> 'c'"),
            ("!a <-> b", "!'a' <-> 'b'"),
            ("((a))", "'a'"),
            ("'a b' & c", "'a b' & 'c'"),
        ] {
            assert_eq!(parse_tsquery(input).unwrap(), canonical, "{input}");
        }
        for malformed in [
            "", "a b", "a &", "& a", "()", "(a", "a)", "a !b", "!", "a & & b", "(a | ) b",
            "a <-> ", "<-> a", "a (b)", "(a) b",
        ] {
            let err = parse_tsquery(malformed).unwrap_err();
            assert_eq!(err.sqlstate(), "42601", "{malformed:?}: {err}");
        }
    }

    #[test]
    fn to_tsvector_matches_the_reference_simple_output() {
        // The reference engine: SELECT to_tsvector('simple', 'The quick brown fox') -> 'brown':3 'fox':4 'quick':2 'the':1
        assert_eq!(
            to_tsvector("simple", "The quick brown fox").unwrap(),
            "'brown':3 'fox':4 'quick':2 'the':1"
        );
        // Repeats collect ascending positions on one lexeme; punctuation separates.
        assert_eq!(
            to_tsvector("simple", "a b, a. b a").unwrap(),
            "'a':1,3,5 'b':2,4"
        );
        // Digits are lexemes too; case folds.
        assert_eq!(
            to_tsvector("simple", "Abc123 42").unwrap(),
            "'42':2 'abc123':1"
        );
        // Empty input -> empty tsvector.
        assert_eq!(to_tsvector("simple", " .,! ").unwrap(), "");
        // An interior quote is doubled in the canonical form.
        assert_eq!(to_tsvector("simple", "it's").unwrap(), "'it':1 's':2");
    }

    #[test]
    fn unknown_configuration_is_rejected() {
        // A configuration this server does not have is a name that resolves to nothing (`42704`),
        // not a feature gap: `0A000` would invite a migration tool to skip the statement instead of
        // telling the caller to name a configuration that exists.
        for err in [
            to_tsvector("french", "x"),
            to_tsquery("french", "x"),
            plainto_tsquery("french", "x"),
        ] {
            let err = err.expect_err("an unknown configuration is refused");
            assert_eq!(err.sqlstate(), "42704", "got {err}");
        }
    }

    #[test]
    fn english_stemmer_matches_snowball() {
        // A battery of known Snowball-English (Porter2) pairs exercising every step: plurals (1a),
        // ed/ing with the at/bl/iz, double-consonant, and short-word repairs (1b), y->i (1c), the
        // derivational tables (2/3/4), final-e/l cleanup (5), both exception lists, and the
        // gener/commun region prefixes.
        for (word, stem) in [
            ("caresses", "caress"),
            ("ponies", "poni"),
            ("ties", "tie"),
            ("cries", "cri"),
            ("gaps", "gap"),
            ("gas", "gas"),
            ("kiwis", "kiwi"),
            ("foxes", "fox"),
            ("dogs", "dog"),
            ("cats", "cat"),
            ("rats", "rat"),
            ("agreed", "agre"),
            ("feed", "feed"),
            ("jumped", "jump"),
            ("running", "run"),
            ("hopping", "hop"),
            ("hoping", "hope"),
            ("filing", "file"),
            ("sing", "sing"),
            ("singing", "sing"),
            ("skating", "skate"),
            ("sized", "size"),
            ("controlling", "control"),
            ("lazy", "lazi"),
            ("happy", "happi"),
            ("cry", "cri"),
            ("by", "by"),
            ("say", "say"),
            ("quickly", "quick"),
            ("knightly", "knight"),
            ("relational", "relat"),
            ("conditional", "condit"),
            ("national", "nation"),
            ("university", "univers"),
            ("communication", "communic"),
            ("generously", "generous"),
            ("apple", "appl"),
            ("ate", "ate"),
            // Exception list 1 and the post-1a invariants.
            ("dying", "die"),
            ("lying", "lie"),
            ("skies", "sky"),
            ("news", "news"),
            ("early", "earli"),
            ("only", "onli"),
            ("inning", "inning"),
            ("proceed", "proceed"),
            ("succeed", "succeed"),
            // Words of <= 2 letters are unchanged.
            ("ox", "ox"),
            ("a", "a"),
        ] {
            assert_eq!(porter2::stem(word), stem, "stem({word:?})");
        }
    }

    #[test]
    fn english_tsvector_drops_stopwords_but_keeps_their_positions() {
        // The canonical example from the reference engine's own documentation.
        assert_eq!(
            to_tsvector("english", "a fat  cat sat on a mat - it ate a fat rats").unwrap(),
            "'ate':9 'cat':3 'fat':2,11 'mat':7 'rat':12 'sat':4"
        );
        assert_eq!(
            to_tsvector("english", "The quick brown foxes jumped over the lazy dogs").unwrap(),
            "'brown':3 'dog':9 'fox':4 'jump':5 'lazi':8 'quick':2"
        );
        // All-stopword input -> empty tsvector; digit tokens skip the stopword/stem pipeline.
        assert_eq!(to_tsvector("english", "the of and").unwrap(), "");
        assert_eq!(
            to_tsvector("english", "the42 12 the").unwrap(),
            "'12':2 'the42':1"
        );
    }

    #[test]
    fn english_tsquery_stems_and_elides_stopwords() {
        assert_eq!(
            to_tsquery("english", "The & Fat & Rats").unwrap(),
            "'fat' & 'rat'"
        );
        // A stopword operand collapses the node to its other side; a negated stopword drops.
        assert_eq!(to_tsquery("english", "fat & the").unwrap(), "'fat'");
        assert_eq!(to_tsquery("english", "fat & !the").unwrap(), "'fat'");
        assert_eq!(to_tsquery("english", "the | fat").unwrap(), "'fat'");
        // An all-stopword query is the empty query (matches nothing).
        assert_eq!(to_tsquery("english", "the").unwrap(), "");
        assert!(!ts_match("'fat':1", &to_tsquery("english", "the").unwrap()).unwrap());
        // plainto stems and drops stopwords too.
        assert_eq!(
            plainto_tsquery("english", "The Fat Rats").unwrap(),
            "'fat' & 'rat'"
        );
        // The full english round trip matches.
        let tv = to_tsvector("english", "The quick brown foxes jumped").unwrap();
        assert!(ts_match(&tv, &to_tsquery("english", "foxes & jumping").unwrap()).unwrap());
    }

    #[test]
    fn to_tsquery_canonicalizes_like_the_reference() {
        // The reference engine: SELECT to_tsquery('simple', 'fox & quick') -> 'fox' & 'quick'
        assert_eq!(
            to_tsquery("simple", "fox & quick").unwrap(),
            "'fox' & 'quick'"
        );
        assert_eq!(to_tsquery("simple", "Fox").unwrap(), "'fox'");
        // Parens kept only where precedence needs them (the reference engine prints interior spaces).
        assert_eq!(
            to_tsquery("simple", "a & (b | c)").unwrap(),
            "'a' & ( 'b' | 'c' )"
        );
        assert_eq!(to_tsquery("simple", "(a | b)").unwrap(), "'a' | 'b'");
        assert_eq!(
            to_tsquery("simple", "a | b & c").unwrap(),
            "'a' | 'b' & 'c'"
        );
        assert_eq!(to_tsquery("simple", "!a & b").unwrap(), "!'a' & 'b'");
        assert_eq!(to_tsquery("simple", "!(a | b)").unwrap(), "!( 'a' | 'b' )");
        // Quoted lexemes may hold spaces/quotes.
        assert_eq!(
            to_tsquery("simple", "'it''s' | fine").unwrap(),
            "'it''s' | 'fine'"
        );
    }

    #[test]
    fn malformed_tsquery_is_a_42601_syntax_error() {
        for bad in ["", "&", "a &", "& a", "(a", "a)", "a b", "''"] {
            match to_tsquery("simple", bad) {
                Err(Error::Coded { sqlstate, .. }) => {
                    assert_eq!(sqlstate, "42601", "input {bad:?}");
                },
                other => panic!("expected 42601 for {bad:?}, got {other:?}"),
            }
        }
        // Weight forms are loud Unsupported, not silent misparse.
        assert!(matches!(
            to_tsquery("simple", "a:*"),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn plainto_tsquery_ands_the_lexemes() {
        assert_eq!(
            plainto_tsquery("simple", "The Fat Rats").unwrap(),
            "'the' & 'fat' & 'rats'"
        );
        // Operators are plain text here, not syntax; empty input -> empty query.
        assert_eq!(plainto_tsquery("simple", "a & b").unwrap(), "'a' & 'b'");
        assert_eq!(plainto_tsquery("simple", "").unwrap(), "");
    }

    #[test]
    fn ts_match_evaluates_the_boolean_structure() {
        let tv = to_tsvector("simple", "The quick brown fox").unwrap();
        assert!(ts_match(&tv, "'fox' & 'quick'").unwrap());
        assert!(!ts_match(&tv, "'fox' & 'lazy'").unwrap());
        assert!(ts_match(&tv, "'fox' | 'lazy'").unwrap());
        assert!(ts_match(&tv, "'fox' & !'lazy'").unwrap());
        assert!(!ts_match(&tv, "!'fox'").unwrap());
        assert!(ts_match(&tv, "!( 'lazy' | 'dog' )").unwrap());
        // The empty query matches nothing; an empty tsvector still satisfies a negation.
        assert!(!ts_match(&tv, "").unwrap());
        assert!(ts_match("", "!'fox'").unwrap());
        // Bare and positioned tsvector forms are accepted; weights are ignored for matching.
        assert!(ts_match("fox:1 quick", "'fox' & 'quick'").unwrap());
        assert!(ts_match("'fox':1A 'dog':2B", "'dog'").unwrap());
    }

    /// Assert two `real` scores are equal to within a float4 epsilon.
    fn approx(got: f32, want: f32) {
        assert!((got - want).abs() < 1e-6, "got {got}, want {want}");
    }

    #[test]
    fn phrase_cast_renders_canonically() {
        // Every pair pinned against the reference engine (a differential corpus).
        for (input, expect) in [
            ("a <-> b", "'a' <-> 'b'"),
            ("a <2> b", "'a' <2> 'b'"),
            ("a <0> b", "'a' <0> 'b'"),
            ("a <1> b", "'a' <-> 'b'"),
            ("a <16384> b", "'a' <16384> 'b'"),
            ("(a | b) <-> c", "( 'a' | 'b' ) <-> 'c'"),
            ("(a & b) <-> c", "( 'a' & 'b' ) <-> 'c'"),
            ("!a <-> b", "!'a' <-> 'b'"),
            ("!(a | b) <-> c", "!( 'a' | 'b' ) <-> 'c'"),
            ("a <-> b <-> c", "'a' <-> 'b' <-> 'c'"),
            ("a <-> (b <-> c)", "'a' <-> ( 'b' <-> 'c' )"),
            ("a <-> b & c", "'a' <-> 'b' & 'c'"),
            ("a & b <-> c", "'a' & 'b' <-> 'c'"),
            ("!a <-> b | c", "!'a' <-> 'b' | 'c'"),
            ("!(a <-> b)", "!( 'a' <-> 'b' )"),
        ] {
            assert_eq!(parse_tsquery(input).unwrap(), expect, "input {input:?}");
        }
        assert_eq!(numnode("a <-> b").unwrap(), 3);
        assert_eq!(numnode("a <-> b <-> c").unwrap(), 5);
        assert_eq!(numnode("(a | b) <-> c").unwrap(), 5);
    }

    #[test]
    fn phrase_distance_limits_match_the_reference() {
        // 16384 is the ceiling; above it is the reference engine's 22023, a garbled operator or
        // missing operand its 42601.
        let over = parse_tsquery("a <16385> b").expect_err("over-limit distance");
        assert_eq!(over.sqlstate(), "22023");
        let missing = parse_tsquery("a <-> ").expect_err("missing operand");
        assert_eq!(missing.sqlstate(), "42601");
        let garbled = parse_tsquery("a <x> b").expect_err("garbled operator");
        assert_eq!(garbled.sqlstate(), "42601");
    }

    #[test]
    fn english_phrase_elision_folds_stopword_spans() {
        // Dropped stopwords widen the surviving phrase distance, like the reference engine.
        for (input, expect) in [
            ("the <-> cat", "'cat'"),
            ("cat <-> the", "'cat'"),
            ("supernovae <-> the <-> stars", "'supernova' <2> 'star'"),
            ("cat <2> the <3> dog", "'cat' <5> 'dog'"),
            ("the <-> cat <-> dog", "'cat' <-> 'dog'"),
            ("cat <-> (dog <-> the)", "'cat' <-> 'dog'"),
            ("cats <-> (the <-> rats)", "'cat' <2> 'rat'"),
            ("(cat <-> the) <2> dog", "'cat' <3> 'dog'"),
            ("fatal <-> rats", "'fatal' <-> 'rat'"),
            ("the <-> the", ""),
        ] {
            assert_eq!(
                to_tsquery("english", input).unwrap(),
                expect,
                "input {input:?}"
            );
        }
    }

    #[test]
    fn phrase_match_is_position_accurate() {
        // The whole battery is pinned against the reference engine (a differential corpus).
        let doc = |text| to_tsvector("simple", text).unwrap();
        for (text, query, expect) in [
            ("a b c", "a <-> b", true),
            ("a b c", "a <-> c", false),
            ("a b c", "a <2> c", true),
            ("a a", "a <0> a", true),
            // AND inside a phrase needs a shared position, not co-occurrence.
            ("a b c", "(a & b) <-> c", false),
            ("x b, x c", "(b & c) <-> x", false),
            ("a b c", "(a | b) <-> c", true),
            // A negated operand holds wherever the word is absent — including positions
            // outside the document.
            ("a b", "a <-> !b", false),
            ("a c", "a <-> !b", true),
            ("a", "a <-> !b", true),
            ("b x", "!a <-> b", true),
            ("a b", "!a <-> b", false),
            ("c b", "!a <-> b", true),
            ("x y", "!a <-> !b", true),
            // A nested phrase spans edge-to-edge: the distance runs from the left operand's
            // end to the right operand's start.
            ("a b c", "a <2> (b <-> c)", false),
            ("a b c", "(a <-> b) <-> c", true),
            ("a b c", "!(a <-> b) <-> c", false),
            ("x b c", "!(a <-> b) <-> c", true),
        ] {
            assert_eq!(
                ts_match(&doc(text), query).unwrap(),
                expect,
                "doc {text:?} query {query:?}"
            );
        }
        // A stripped (position-less) document never satisfies a phrase; the empty document
        // still satisfies a fully negated one.
        let stripped = strip(&doc("a b")).unwrap();
        assert!(!ts_match(&stripped, "a <-> b").unwrap());
        assert!(ts_match("", "!a <-> !b").unwrap());
    }

    #[test]
    fn phraseto_tsquery_chains_by_position() {
        assert_eq!(
            phraseto_tsquery("english", "The Fat Rats").unwrap(),
            "'fat' <-> 'rat'"
        );
        // The dropped stopwords leave a gap the distance preserves.
        assert_eq!(
            phraseto_tsquery("english", "The Cat and the Rat").unwrap(),
            "'cat' <3> 'rat'"
        );
        assert_eq!(phraseto_tsquery("simple", "a b").unwrap(), "'a' <-> 'b'");
        assert_eq!(phraseto_tsquery("english", "cat").unwrap(), "'cat'");
        assert_eq!(phraseto_tsquery("english", "the").unwrap(), "");
    }

    #[test]
    fn tsquery_phrase_joins_with_identity_for_empty() {
        assert_eq!(tsquery_phrase("cat", "dog", 1).unwrap(), "'cat' <-> 'dog'");
        assert_eq!(
            tsquery_phrase("cat", "dog", 10).unwrap(),
            "'cat' <10> 'dog'"
        );
        assert_eq!(
            tsquery_phrase("cat & fox", "dog", 1).unwrap(),
            "( 'cat' & 'fox' ) <-> 'dog'"
        );
        assert_eq!(tsquery_phrase("cat", "", 1).unwrap(), "'cat'");
        assert_eq!(tsquery_phrase("", "dog", 1).unwrap(), "'dog'");
        assert_eq!(
            tsquery_phrase("cat", "dog", 16385).unwrap_err().sqlstate(),
            "22023"
        );
    }

    #[test]
    fn phrase_rank_paths_match_the_reference() {
        // ts_rank routes a phrase through the proximity (AND) path; ts_rank_cd only forms a
        // cover where the words actually sit at the phrase distance.
        let doc = to_tsvector("simple", "a b c").unwrap();
        assert_eq!(
            format!("{:?}", ts_rank(&doc, "a <-> b", 0).unwrap()),
            "0.09910322"
        );
        assert_eq!(
            format!("{:?}", ts_rank_cd(&doc, "a <-> b", 0).unwrap()),
            "0.1"
        );
        let apart = to_tsvector("simple", "a x b").unwrap();
        assert_eq!(
            format!("{:?}", ts_rank_cd(&apart, "a <-> b", 0).unwrap()),
            "0.0"
        );
    }

    #[test]
    fn a_cover_never_takes_in_a_word_the_query_excludes() {
        let rank_cd = |text: &str, query: &str, method: i32| {
            let doc = to_tsvector("simple", text).unwrap();
            format!("{:?}", ts_rank_cd(&doc, query, method).unwrap())
        };
        // A document holding the excluded word forms no cover for `!word` alone.
        assert_eq!(rank_cd("kopi teh susu", "!teh", 0), "0.0");
        assert_eq!(rank_cd("kopi kopi kopi teh", "!kopi", 0), "0.0");
        // `c & !d`: the second `c` comes after a `d`, so only the first one is a cover.
        assert_eq!(rank_cd("a b c d e f g h a b c", "c & !d", 0), "0.1");
        assert_eq!(rank_cd("a b c d e f g h a b c", "a <-> b & !c", 0), "0.1");
        assert_eq!(rank_cd("biji kopi", "kopi & !teh", 0), "0.1");
        // Bit 16 divides by the base-2 log of the count of unique words plus one.
        assert_eq!(rank_cd("biji kopi", "kopi", 16), "0.06309298");
    }

    #[test]
    fn a_weights_array_sets_each_classs_weight() {
        let doc = to_tsvector("simple", "biji kopi").unwrap();
        let ones = weights_from(&[Some(1.0); 4]).unwrap();
        assert_eq!(
            format!("{:?}", ts_rank_weighted(&ones, &doc, "kopi", 0).unwrap()),
            "0.6079271"
        );
        assert_eq!(
            format!("{:?}", ts_rank_cd_weighted(&ones, &doc, "kopi", 0).unwrap()),
            "1.0"
        );
        // A negative weight stands for its class's default; a fifth element is ignored.
        let defaults = weights_from(&[Some(-1.0), Some(-1.0), Some(-1.0), Some(-1.0), Some(5.0)]);
        assert_eq!(
            defaults.unwrap().map(f32::to_bits),
            DEFAULT_WEIGHTS.map(f32::to_bits)
        );
        for (array, code) in [
            (vec![Some(0.1); 3], "2202E"),
            (vec![Some(0.1), None, Some(0.1), Some(0.1)], "22004"),
            (vec![Some(0.1), Some(0.1), Some(0.1), Some(1.5)], "22023"),
        ] {
            let Err(Error::Coded { sqlstate, .. }) = weights_from(&array) else {
                panic!("{array:?} should be refused");
            };
            assert_eq!(sqlstate, code);
        }
    }

    #[test]
    fn ts_rank_scores_match_the_reference_algorithm() {
        // The canonical single-term score the reference engine documents: 0.1 / (pi^2/6).
        approx(ts_rank("'fox':1", "'fox'", 0).unwrap(), 0.060_792_71);
        // It renders as the shortest float4 decimal, exactly like the reference engine.
        assert_eq!(
            super::super::display::value_text(&real_score("'fox':1", "'fox'")),
            "0.06079271"
        );

        // AND (proximity) scores, every expectation measured on the reference engine itself,
        // not hand-derived (which is how the original 1/d² error
        // slipped through): sqrt(0.1·0.1·word_distance(d)).
        approx(
            ts_rank("'a':1 'b':2", "'a' & 'b'", 0).unwrap(),
            0.099_103_22,
        );
        approx(
            ts_rank("'a':2 'b':4", "'a' & 'b'", 0).unwrap(),
            0.098_500_855,
        );
        approx(
            ts_rank("'a':1 'b':10", "'a' & 'b'", 0).unwrap(),
            0.051_744_01,
        );
        // Multiple pairs combine as 1 - prod(1 - curw): cat@1,3 dog@2 → two adjacent pairs.
        approx(
            ts_rank("'cat':1,3 'dog':2", "'cat' & 'dog'", 0).unwrap(),
            0.188_385,
        );
        // An AND with no co-occurring pair (one operand missing) floors at the reference engine's 1e-20 sentinel.
        approx(ts_rank("'cat':1", "'cat' & 'dog'", 0).unwrap(), 1e-20);

        // Repeats raise the OR score above a single occurrence.
        let once = ts_rank("'fox':1", "'fox'", 0).unwrap();
        let twice = ts_rank("'fox':1,2", "'fox'", 0).unwrap();
        assert!(twice > once, "{twice} !> {once}");

        // A non-matching document and an empty query both rank 0.
        approx(ts_rank("'cat':1", "'fox'", 0).unwrap(), 0.0);
        approx(ts_rank("'fox':1", "", 0).unwrap(), 0.0);

        // Normalization bit 32 (rank/(rank+1)) maps the score into (0, 1); the reference engine yields 0.09016734.
        let normed = ts_rank("'a':1 'b':2", "'a' & 'b'", 32).unwrap();
        approx(normed, 0.090_167_34);
    }

    #[test]
    fn ts_rank_cd_rewards_cover_density() {
        // A single adjacent cover of two default-weight terms: coverlen/sum(1/w) = 2/20 = 0.1.
        approx(ts_rank_cd("'a':1 'b':2", "'a' & 'b'", 0).unwrap(), 0.1);
        // The same pair spread out is discounted by the noise inside the cover: 0.1 / (1 + 8).
        approx(
            ts_rank_cd("'a':1 'b':10", "'a' & 'b'", 0).unwrap(),
            0.1 / 9.0,
        );
        // No cover (one term missing) ranks 0; the empty query ranks 0.
        approx(ts_rank_cd("'a':1", "'a' & 'b'", 0).unwrap(), 0.0);
        approx(ts_rank_cd("'a':1 'b':2", "", 0).unwrap(), 0.0);
    }

    #[test]
    fn tsvector_functions_match_the_reference() {
        // length = distinct lexeme count; strip drops positions/weights (sorted, quoted).
        assert_eq!(tsvector_length("cat:1 dog:2,3 fox:4").unwrap(), 3);
        assert_eq!(tsvector_length("cat dog cat").unwrap(), 2);
        assert_eq!(tsvector_length("").unwrap(), 0);
        assert_eq!(strip("cat:1A dog:2,3 fox:4B").unwrap(), "'cat' 'dog' 'fox'");
        assert_eq!(strip("cat dog").unwrap(), "'cat' 'dog'");
        assert_eq!(strip("").unwrap(), "");
    }

    #[test]
    fn setweight_overwrites_every_position() {
        // Every position takes the new weight; A/B/C render, D elides; a bare lexeme is unchanged.
        assert_eq!(
            setweight("cat:1 dog:2,3", "A").unwrap(),
            "'cat':1A 'dog':2A,3A"
        );
        assert_eq!(setweight("cat:1A dog:2", "B").unwrap(), "'cat':1B 'dog':2B");
        assert_eq!(setweight("cat:1A dog:2", "D").unwrap(), "'cat':1 'dog':2");
        assert_eq!(setweight("cat dog:2", "C").unwrap(), "'cat' 'dog':2C");
        assert_eq!(setweight("cat:1", "a").unwrap(), "'cat':1A");
        // An unrecognized weight is the reference engine's 22023 error.
        match setweight("cat:1", "Z") {
            Err(Error::Coded { sqlstate, message }) => {
                assert_eq!(sqlstate, "22023");
                assert_eq!(message, "unrecognized weight: \"Z\"");
            },
            other => panic!("expected 22023, got {other:?}"),
        }
        assert!(setweight("cat:1", "AB").is_err());
        assert!(setweight("cat:1", "").is_err());
    }

    #[test]
    fn tsvector_concat_offsets_the_right_operand() {
        // The right side's positions shift up by the left side's maximum position.
        assert_eq!(
            tsvector_concat("cat:1 dog:2", "bird:1 cat:2").unwrap(),
            "'bird':3 'cat':1,4 'dog':2"
        );
        assert_eq!(tsvector_concat("a:1", "b:1").unwrap(), "'a':1 'b':2");
        // A position-less left operand contributes a zero offset.
        assert_eq!(tsvector_concat("a", "a:1").unwrap(), "'a':1");
        assert_eq!(tsvector_concat("", "a:1").unwrap(), "'a':1");
        assert_eq!(tsvector_concat("a:1", "").unwrap(), "'a':1");
        assert_eq!(tsvector_concat("cat", "dog").unwrap(), "'cat' 'dog'");
        // Weights survive the offset+merge.
        assert_eq!(tsvector_concat("a:1A", "a:1B").unwrap(), "'a':1A,2B");
        assert_eq!(
            tsvector_concat("cat:1,2 cat:3", "cat:1").unwrap(),
            "'cat':1,2,3,4"
        );
    }

    #[test]
    fn numnode_counts_every_node() {
        assert_eq!(numnode("cat").unwrap(), 1);
        assert_eq!(numnode("cat & dog").unwrap(), 3);
        assert_eq!(numnode("!cat").unwrap(), 2);
        assert_eq!(numnode("( cat & dog ) | !fox").unwrap(), 6);
        assert_eq!(numnode("!( cat & dog ) | ( a & b & c )").unwrap(), 10);
        assert_eq!(numnode("").unwrap(), 0);
    }

    #[test]
    fn tsquery_combine_renders_like_the_reference() {
        // OR / AND / NOT combine, case preserved (the operands are already canonical values).
        assert_eq!(ts_or("'cat'", "'dog'").unwrap(), "'cat' | 'dog'");
        assert_eq!(ts_and("'cat'", "'dog'").unwrap(), "'cat' & 'dog'");
        assert_eq!(ts_not("'cat'").unwrap(), "!'cat'");
        assert_eq!(ts_or("'Cat'", "'DOG'").unwrap(), "'Cat' | 'DOG'");
        // Precedence-driven parenthesization is reused from `render`.
        assert_eq!(
            ts_and("'cat' | 'dog'", "'fox'").unwrap(),
            "( 'cat' | 'dog' ) & 'fox'"
        );
        assert_eq!(
            ts_and("'cat' & 'fox'", "'dog'").unwrap(),
            "'cat' & 'fox' & 'dog'"
        );
        assert_eq!(
            ts_or("'a' & 'b'", "'c' & 'd'").unwrap(),
            "'a' & 'b' | 'c' & 'd'"
        );
        assert_eq!(ts_not("'a' & 'b'").unwrap(), "!( 'a' & 'b' )");
        // An empty operand is the identity under &/|/!.
        assert_eq!(ts_or("", "'dog'").unwrap(), "'dog'");
        assert_eq!(ts_and("'cat'", "").unwrap(), "'cat'");
        assert_eq!(ts_not("").unwrap(), "");
        assert_eq!(ts_or("", "").unwrap(), "");
    }

    /// Helper: rank `'fox'` in a document and wrap the score the way the executor renders it.
    fn real_score(tsvector: &str, tsquery: &str) -> crate::ast::Value {
        let r = ts_rank(tsvector, tsquery, 0).unwrap();
        crate::ast::Value::Float(
            r.to_string()
                .parse::<f64>()
                .unwrap_or_else(|_| f64::from(r)),
        )
    }

    #[test]
    fn indonesian_stemmer_roots_common_derivations() {
        // Helper: the single lexeme of to_tsvector('indonesian', word).
        let stem = |w: &str| -> String {
            let v = to_tsvector("indonesian", w).unwrap();
            v.split('\'').nth(1).unwrap_or("").to_owned()
        };
        // Regular derivations reduce to their root across prefixes and suffixes.
        for (word, root) in [
            ("makanan", "makan"),
            ("dimakan", "makan"),
            ("makananku", "makan"),
            ("membaca", "baca"),
            ("pembaca", "baca"),
            ("dibaca", "baca"),
            ("bacaan", "baca"),
            ("membacakan", "baca"),
            ("menulis", "tulis"),
            ("penulis", "tulis"),
            ("tulisan", "tulis"),
            ("ditulis", "tulis"),
            ("menyapu", "sapu"),
            ("penyapu", "sapu"),
            ("disapu", "sapu"),
            ("mengambil", "ambil"),
            ("pengambilan", "ambil"),
            ("diambil", "ambil"),
            ("belajar", "ajar"),
            ("pelajaran", "ajar"),
            ("mengajar", "ajar"),
            ("diajar", "ajar"),
            ("berlari", "lari"),
            ("pelari", "lari"),
            ("berjalan", "jalan"),
            ("perjalanan", "jalan"),
            ("terbaik", "baik"),
            ("menghitung", "hitung"),
            ("penghitungan", "hitung"),
            ("mencari", "cari"),
            ("pencarian", "cari"),
            ("dicari", "cari"),
            ("memukul", "pukul"),
            ("dipukul", "pukul"),
            ("mengecat", "cat"),
            ("permainan", "main"),
            ("dimainkan", "main"),
            ("rumahnya", "rumah"),
            ("bukuku", "buku"),
        ] {
            assert_eq!(stem(word), root, "stem({word})");
        }
        // A short root (<= 2 syllables) and a genuine root that merely begins like a prefix are left
        // whole rather than over-stripped.
        assert_eq!(stem("makan"), "makan");
        assert_eq!(stem("buku"), "buku");
        assert_eq!(stem("pergi"), "pergi");
    }

    #[test]
    fn indonesian_drops_stopwords_and_keeps_positions() {
        // `yang`, `di`, `dan` are stopwords: dropped, but their positions stay consumed.
        assert_eq!(
            to_tsvector("indonesian", "buku yang dibaca").unwrap(),
            "'baca':3 'buku':1"
        );
        assert_eq!(to_tsvector("indonesian", "dan di ke").unwrap(), "");
    }

    #[test]
    fn indonesian_query_matches_inflected_document() {
        // A query root matches an inflected document word because both reduce to the same lexeme.
        let doc = to_tsvector("indonesian", "Mereka membaca buku itu").unwrap();
        assert!(ts_match(&doc, &to_tsquery("indonesian", "baca").unwrap()).unwrap());
        assert!(ts_match(&doc, &to_tsquery("indonesian", "membaca").unwrap()).unwrap());
        // plainto_tsquery stems each word and ANDs them.
        assert!(ts_match(&doc, &plainto_tsquery("indonesian", "dibaca").unwrap()).unwrap());
    }

    #[test]
    fn indonesian_unknown_config_still_rejected_but_indonesian_accepted() {
        assert!(to_tsvector("indonesian", "buku").is_ok());
        assert!(to_tsvector("klingon", "buku").is_err());
    }
}
