//! Spoken-name keys for `Locator { match: spoken }`.
//!
//! A mechanical, deterministic accessible-name normalisation for labels that were spoken rather
//! than typed: case, whitespace and a trailing run of sentence punctuation are ignored, and
//! everything else stays significant. It is not fuzzy matching and knows nothing about language.

use unicode_normalization::UnicodeNormalization;

use crate::pyfmt::is_space;

/// Terminal punctuation that speech recognisers add or drop. Only a trailing run is ignored
/// (spaces inside the run too); the same characters anywhere else in a name stay significant.
const TRAILING_PUNCTUATION: [char; 7] = ['.', ',', '!', '?', ';', ':', '…'];

/// A name's normalised words; empty means nothing is left to match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpokenNameKey {
    pub words: Vec<String>,
}

impl SpokenNameKey {
    /// The normalised words joined without spaces.
    pub fn compact(&self) -> String {
        self.words.concat()
    }
}

/// Normalises `text` for spoken-name matching.
///
/// NFC, case-folding and NFC again (canonical caseless matching; no NFKC, so compatibility
/// characters stay distinct), then a trailing run of `TRAILING_PUNCTUATION` removed, then split at
/// whitespace (format characters such as zero-width joiners stay significant).
pub fn normalize_spoken_name(text: &str) -> SpokenNameKey {
    let mut folded = String::with_capacity(text.len());
    for c in text.nfc() {
        push_case_folded(&mut folded, c);
    }
    let folded: String = folded.nfc().collect();
    let trimmed =
        folded.trim_end_matches(|c: char| is_space(c) || TRAILING_PUNCTUATION.contains(&c));
    let words = trimmed.split(is_space).filter(|word| !word.is_empty());
    SpokenNameKey { words: words.map(str::to_owned).collect() }
}

/// Whether a spoken query names this candidate.
///
/// The same words always match. A multi-word query also matches a single-word candidate with the
/// same characters ("save as" names "SaveAs"), since the query supplied the word boundaries and
/// the label joined them. A single-word query never matches a multi-word candidate: how "saveas"
/// splits into words is not guessed. An empty query matches nothing.
pub fn spoken_name_matches(query: &SpokenNameKey, candidate: &SpokenNameKey) -> bool {
    if query.words.is_empty() {
        return false;
    }
    query.words == candidate.words
        || (query.words.len() > 1
            && candidate.words.len() == 1
            && query.compact() == candidate.words[0])
}

/// `str.casefold()`.
pub fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        push_case_folded(&mut out, c);
    }
    out
}

/// `" ".join(text.split())`.
pub fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split(is_space).filter(|word| !word.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Appends the full Unicode case folding of `c`.
///
/// The standard library has no case folding, but lowercasing the uppercase mapping equals it for
/// every character except the ones named here.
fn push_case_folded(out: &mut String, c: char) {
    match c {
        // Dotless i folds to itself, though its uppercase is a plain I.
        'ı' => out.push(c),
        'ẞ' => out.push_str("ss"),
        // Cherokee folds to uppercase: its lowercase letters were encoded later.
        '\u{13a0}'..='\u{13ff}' | '\u{ab70}'..='\u{abbf}' => out.extend(c.to_uppercase()),
        _ => out.extend(c.to_uppercase().flat_map(char::to_lowercase)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(query: &str, candidate: &str) -> bool {
        spoken_name_matches(&normalize_spoken_name(query), &normalize_spoken_name(candidate))
    }

    fn words(text: &str) -> Vec<String> {
        normalize_spoken_name(text).words
    }

    #[test]
    fn canonical_and_case_differences_match() {
        for (query, candidate) in [
            ("R\u{e9}sum\u{e9}", "Re\u{301}sume\u{301}"),
            // Case folding can emit decomposed text, so NFC runs again after it.
            ("\u{390}", "\u{3aa}\u{301}"),
            ("STRASSE", "stra\u{df}e"),
            ("STRASSE", "STRA\u{1e9e}E"),
            // A final sigma is the same letter.
            ("\u{3a3}\u{391}\u{3a3}", "\u{3c3}\u{3b1}\u{3c2}"),
            ("\u{13a0}", "\u{ab70}"),
        ] {
            assert!(matches(query, candidate), "{query:?} {candidate:?}");
        }
        assert!(!matches("i", "\u{131}"));
    }

    #[test]
    fn compatibility_characters_stay_distinct() {
        for (query, candidate) in
            [("save", "\u{ff33}\u{ff41}\u{ff56}\u{ff45}"), ("1", "\u{2460}"), ("x2", "x\u{b2}")]
        {
            assert!(!matches(query, candidate), "{query:?} {candidate:?}");
        }
    }

    #[test]
    fn whitespace_separates_words() {
        for text in
            ["save  as", "save\tas", "save\nas", "save\u{a0}as", "save\u{1f}as", "  Save \t\n As  "]
        {
            assert_eq!(words(text), ["save", "as"], "{text:?}");
        }
    }

    #[test]
    fn collapse_whitespace_trims_and_joins_like_python() {
        assert_eq!(collapse_whitespace("  Save \t\n\u{1f}\u{a0} As  "), "Save As");
        assert_eq!(collapse_whitespace(" \n"), "");
    }

    #[test]
    fn format_characters_stay_significant() {
        for c in ['\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}'] {
            let name = format!("save{c}as");
            assert_eq!(words(&name), [name.as_str()]);
            assert!(!matches("saveas", &name));
            assert!(!matches("save as", &name));
        }
    }

    #[test]
    fn trailing_punctuation_runs_are_ignored() {
        for tail in
            [".", ",", "!", "?", ";", ":", "…", "?!...", ",;:", "!!!", " . . .", " , ?", " … ."]
        {
            assert_eq!(words(&format!("Save As{tail}")), ["save", "as"], "{tail:?}");
            assert!(matches(&format!("save as{tail}"), "Save As"), "{tail:?}");
        }
    }

    #[test]
    fn other_trailing_characters_stay_significant() {
        for mark in [")", "'", "\"", "-", "+", "%", "\u{3002}", "\u{ff01}"] {
            assert_eq!(words(&format!("Save{mark}")), [format!("save{mark}")]);
        }
    }

    #[test]
    fn internal_and_leading_punctuation_stays_significant() {
        for (query, candidate) in [
            ("v12", "v1.2"),
            ("C", "C#"),
            ("C", "C++"),
            ("AB", "A/B"),
            ("RD", "R&D"),
            ("saveas", "Save-As"),
            ("save as", "Save-As"),
            ("50", "50%"),
            ("Save", "...Save"),
            ("qu\u{e9}", "\u{bf}Qu\u{e9}?"),
        ] {
            assert!(!matches(query, candidate), "{query:?} {candidate:?}");
        }
        for (query, candidate) in [
            ("c#", "C#"),
            ("a/b", "A/B"),
            ("save-as", "Save-As."),
            ("\u{bf}qu\u{e9}", "\u{bf}Qu\u{e9}?"),
        ] {
            assert!(matches(query, candidate), "{query:?} {candidate:?}");
        }
    }

    #[test]
    fn a_multi_word_query_may_name_a_joined_label_but_one_word_is_never_split() {
        for (query, candidate, expected) in [
            ("save as", "Save As...", true),
            ("save as", "SaveAs", true),
            ("save as", "Saves A", false),
            ("save as dialog", "SaveAs Dialog", false),
            ("saveas", "SaveAs", true),
            ("saveas", "Save As", false),
            ("saveas", "Saves A", false),
            ("save - as", "Save - As", true),
            ("save - as", "Save-As", true),
            ("save-as", "Save - As", false),
        ] {
            assert_eq!(matches(query, candidate), expected, "{query:?} {candidate:?}");
        }
    }

    #[test]
    fn punctuation_only_text_has_no_words_and_matches_nothing() {
        for text in ["", "   ", "...", "?!…", ". . .", "; :", ",", "\u{a0}"] {
            assert!(words(text).is_empty(), "{text:?}");
            assert!(!matches(text, text), "{text:?}");
        }
    }
}
