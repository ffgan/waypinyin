//! Estimates continuation costs at pure-initials beam boundaries.
use super::{pair_key, sentence_pairs, Lexicon, SentencePath};
use crate::language_model::LanguageModel;
use rustc_hash::FxHashMap;
use std::sync::OnceLock;

#[derive(Clone, Copy)]
struct FollowingChar {
    text: char,
    cost: f64,
}

fn following_chars(lex: &Lexicon) -> &'static [Vec<FollowingChar>; 26] {
    static FOLLOWING_CHARS: OnceLock<[Vec<FollowingChar>; 26]> = OnceLock::new();
    // All sessions share the mapped lexicon; this index only uses dictionary data.
    FOLLOWING_CHARS.get_or_init(|| {
        std::array::from_fn(|index| {
            let mut found: FxHashMap<char, FollowingChar> = FxHashMap::default();
            for edge in lex.edges_for(0, b'a' + index as u8) {
                for word in lex.node_words(edge.node) {
                    let mut chars = lex.text(word.text).chars();
                    let Some(text) = chars.next() else { continue };
                    if chars.next().is_some() {
                        continue;
                    }
                    let cost = -0.7 * (word.score.max(1) as f64).ln();
                    let letter = FollowingChar { text, cost };
                    let best = found.entry(text).or_insert(letter);
                    if cost < best.cost {
                        *best = letter;
                    }
                }
            }
            let mut words: Vec<_> = found.into_values().collect();
            words.sort_by(|a, b| a.cost.total_cmp(&b.cost).then(a.text.cmp(&b.text)));
            words.truncate(24);
            words
        })
    })
}

pub(super) fn trim(
    paths: &mut Vec<SentencePath>,
    width: usize,
    key: u8,
    lex: &Lexicon,
    model: &LanguageModel,
) {
    const PROTECTED: usize = 2;
    if paths.len() <= width {
        return;
    }
    if width <= PROTECTED || !key.is_ascii_lowercase() {
        paths.truncate(width);
        return;
    }
    let following = &following_chars(lex)[usize::from(key - b'a')];
    if following.is_empty() {
        paths.truncate(width);
        return;
    }
    // Preserve the cheapest prefixes for scoring and homophone selection.
    // For the remaining places, favor prefixes that can continue into a
    // common character matching the next typed initial. The estimate is
    // discarded after pruning, so final scores still reflect actual readings.
    let mut estimates = Vec::with_capacity(paths.len() - PROTECTED);
    let mut alternatives: Vec<_> = paths
        .drain(PROTECTED..)
        .map(|path| {
            let after =
                if let Some((_, cost)) = estimates.iter().find(|(chars, _)| *chars == path.chars) {
                    *cost
                } else {
                    let cost = following
                        .iter()
                        .map(|next| {
                            let prior = path
                                .last
                                .and_then(|last| sentence_pairs().get(&pair_key(last, next.text)))
                                .copied()
                                .unwrap_or(-1.5);
                            next.cost
                                - model.weight * model.char_bonus(path.chars, u64::from(next.text))
                                - model.prior_weight * prior
                        })
                        .fold(f64::INFINITY, f64::min);
                    estimates.push((path.chars, cost));
                    cost
                };
            (path.cost + 1.5 * after, path)
        })
        .collect();
    alternatives.sort_by(|a, b| a.0.total_cmp(&b.0));
    paths.extend(
        alternatives
            .into_iter()
            .take(width - PROTECTED)
            .map(|(_, path)| path),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language_model::fingerprint;

    #[test]
    fn next_initial_keeps_a_prefix_with_a_likely_continuation() {
        let body = format!("C\t0\t{}\t{}\t8\n", u32::from('你'), u32::from('好'));
        let data = format!(
            "WAYPINYIN-LM\t1\t42\t{}\n{body}",
            fingerprint(body.as_bytes())
        );
        let model = LanguageModel::parse(data.as_bytes(), 42).unwrap();
        let prefix = |text: char, cost: f64| SentencePath {
            cost,
            text: text.to_string(),
            reading: Vec::new(),
            words: 1,
            last: Some(text),
            chars: [0, u64::from(text)],
            tokens: [0; 2],
            edited: false,
        };
        let mut paths = vec![
            prefix('我', 0.0),
            prefix('他', 1.0),
            prefix('她', 2.0),
            prefix('你', 3.0),
        ];
        trim(&mut paths, 3, b'h', &Lexicon::load(), &model);
        assert_eq!(
            paths
                .iter()
                .map(|path| path.text.as_str())
                .collect::<Vec<_>>(),
            ["我", "他", "你"]
        );
        assert_eq!(paths[2].cost, 3.0);
    }
}
