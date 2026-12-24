//! Speller model for spell-checking and corrections.
//!
//! The spell-checker uses a two-transducer architecture:
//!
//! - **Lexicon**: The acceptor transducer containing valid words in the language
//! - **Mutator** (Error Model): A transducer that models common spelling errors and their corrections
//!
//! During spell-checking, input is processed through both transducers in parallel to find
//! valid corrections with minimal edit distance.
use std::f32;
use std::sync::Arc;

use hashbrown::{HashMap, HashSet};
use serde::{Deserialize, Serialize};
use smol_str::SmolStr;
use unic_emoji_char::is_emoji;
use unic_segment::Graphemes;
use unic_ucd_category::GeneralCategory;

use self::worker::SpellerWorker;
use crate::speller::suggestion::{Suggestion, WeightDetails};
use crate::tokenizer::case_handling::{
    CaseHandler, CaseMutation, case_changed_parts, case_changes, is_all_lower, recase_form,
    starts_upper_case, upper_case, upper_first, word_variants,
};
use crate::transducer::Transducer;
use crate::transducer::reading::Reading;
use crate::transducer::tree_node::Texts;
use crate::types::{FlagDiacriticOperation, SymbolNumber, Weight};
use crate::util::normal::{nfc, nfd};

pub mod error;
pub mod suggestion;

mod subset;
mod worker;

/// `text` in lower case and composed: equal for two spellings of one word that
/// differ in their letters' case or in Unicode's form for them.
fn folded(text: &str) -> String {
    nfc(&text.to_lowercase()).into_owned()
}

/// `suggestion`, which is composed, with each letter that `typed` has too as
/// it was typed there: a letter and its mark typed apart come back apart. What
/// is `typed` to Unicode is `typed` to the byte, so no suggestion can look like
/// the typed word and differ from it.
fn as_typed(suggestion: &str, typed: &str) -> SmolStr {
    if nfc(typed) == suggestion {
        return typed.into();
    }
    let mut as_is = HashMap::new();
    for letter in Graphemes::new(typed) {
        as_is.entry(nfc(letter)).or_insert(letter);
    }
    Graphemes::new(suggestion)
        .map(|letter| as_is.get(letter).copied().unwrap_or(letter))
        .collect()
}

/// Calculate Damerau-Levenshtein distance between pre-split grapheme slices.
///
/// Uses a flat reusable buffer to avoid per-call heap allocation.
/// The buffer is resized as needed and reused across calls.
fn grapheme_damerau_levenshtein(s1: &[&str], s2: &[&str], buf: &mut Vec<usize>) -> usize {
    let len1 = s1.len();
    let len2 = s2.len();

    if len1 == 0 {
        return len2;
    }
    if len2 == 0 {
        return len1;
    }

    let cols = len2 + 1;
    let needed = (len1 + 1) * cols;
    buf.clear();
    buf.resize(needed, 0);

    for i in 0..=len1 {
        buf[i * cols] = i;
    }
    for j in 0..=len2 {
        buf[j] = j;
    }

    for i in 1..=len1 {
        for j in 1..=len2 {
            let cost = if s1[i - 1] == s2[j - 1] { 0 } else { 1 };

            buf[i * cols + j] = std::cmp::min(
                std::cmp::min(
                    buf[(i - 1) * cols + j] + 1, // deletion
                    buf[i * cols + (j - 1)] + 1, // insertion
                ),
                buf[(i - 1) * cols + (j - 1)] + cost, // substitution
            );

            // Transposition
            if i > 1 && j > 1 && s1[i - 1] == s2[j - 2] && s1[i - 2] == s2[j - 1] {
                buf[i * cols + j] =
                    std::cmp::min(buf[i * cols + j], buf[(i - 2) * cols + (j - 2)] + cost);
            }
        }
    }

    buf[len1 * cols + len2]
}

/// Position-bucketed reweight penalties and the resulting additional weight.
#[derive(Clone, Copy, Debug)]
struct ReweightPenalties {
    start: f32,
    /// `-1.0` signals "no middle section" (rendered as "-" in verbose output);
    /// otherwise non-negative.
    mid: f32,
    end: f32,
    additional_weight: Weight,
}

/// Compute reweight penalties for a single suggestion against the case-folded
/// input. Mirrors the alignment/duplicate-grapheme logic previously inlined in
/// `suggest_case`'s `MergeAll` branch — extracted so `FirstResults` can use it
/// too (fixes #65 where mixed-case inputs silently skipped the reweight step).
fn compute_reweight_penalties(
    input_lower: &[&str],
    input_first: Option<&str>,
    sugg_value: &str,
    mutator_weight: Option<Weight>,
    reweight: Option<&ReweightingConfig>,
    dl_buf: &mut Vec<usize>,
) -> ReweightPenalties {
    // No penalties configured: still return a well-formed result, because case
    // handling runs either way.
    let Some(reweight) = reweight else {
        return ReweightPenalties {
            start: 0.0,
            mid: 0.0,
            end: 0.0,
            additional_weight: Weight(0.0),
        };
    };

    // The search hands over what the lexicon wrote, in any form.
    let sugg_value = &*nfc(sugg_value);
    let sugg_lower_str = folded(sugg_value);
    let sugg_lower: Vec<&str> = Graphemes::new(&sugg_lower_str).collect();

    let is_short = input_lower.len() <= 2 && sugg_lower.len() <= 2;

    // Alongside the three distances, the half-open span of input positions the
    // middle edits actually fall in. The three-zone model does not need it —
    // every middle edit costs the same there — but a curve has to know how far
    // into the word the error sat. `None` where no alignment was computed.
    let (start_dist, mid_dist, end_dist, mid_span): (usize, i32, usize, Option<(usize, usize)>) =
        if input_lower.is_empty() && sugg_lower.is_empty() {
            (0, 0, 0, None)
        } else if is_short {
            let start_d = if !input_lower.is_empty() && !sugg_lower.is_empty() {
                if input_lower[0] != sugg_lower[0] {
                    1
                } else {
                    0
                }
            } else {
                input_lower.len().max(sugg_lower.len()).min(1)
            };

            let end_d = if input_lower.len() > 1 && sugg_lower.len() > 1 {
                if input_lower[input_lower.len() - 1] != sugg_lower[sugg_lower.len() - 1] {
                    1
                } else {
                    0
                }
            } else {
                0
            };

            (start_d, -1, end_d, None)
        } else {
            const OFFSETS: [(usize, usize); 4] = [(0, 0), (0, 1), (1, 0), (1, 1)];

            let mut best_score = 0;
            let mut best_alignment = (0, 0, 0, 0, 0, 0, 0, 0, 0);

            for (start_in_off, start_su_off) in &OFFSETS {
                if *start_in_off >= input_lower.len() || *start_su_off >= sugg_lower.len() {
                    continue;
                }

                for (end_in_off, end_su_off) in &OFFSETS {
                    if *end_in_off >= input_lower.len() || *end_su_off >= sugg_lower.len() {
                        continue;
                    }

                    let inp = &input_lower[*start_in_off..];
                    let sug = &sugg_lower[*start_su_off..];

                    let prefix_len = inp
                        .iter()
                        .zip(sug.iter())
                        .take_while(|(a, b)| a == b)
                        .count();

                    let inp_len = input_lower.len() - start_in_off - end_in_off;
                    let sug_len = sugg_lower.len() - start_su_off - end_su_off;

                    if inp_len == 0 || sug_len == 0 {
                        continue;
                    }

                    let inp_for_suffix =
                        &input_lower[*start_in_off..input_lower.len() - end_in_off];
                    let sug_for_suffix = &sugg_lower[*start_su_off..sugg_lower.len() - end_su_off];

                    let suffix_len = inp_for_suffix
                        .iter()
                        .rev()
                        .zip(sug_for_suffix.iter().rev())
                        .take_while(|(a, b)| a == b)
                        .count();

                    let score = prefix_len + suffix_len;

                    if score > best_score {
                        let start_d = if *start_in_off == 0 && *start_su_off == 0 {
                            0
                        } else {
                            grapheme_damerau_levenshtein(
                                &input_lower[0..*start_in_off],
                                &sugg_lower[0..*start_su_off],
                                dl_buf,
                            )
                        };

                        let end_d = if *end_in_off == 0 && *end_su_off == 0 {
                            0
                        } else {
                            grapheme_damerau_levenshtein(
                                &input_lower[input_lower.len().saturating_sub(*end_in_off)..],
                                &sugg_lower[sugg_lower.len().saturating_sub(*end_su_off)..],
                                dl_buf,
                            )
                        };

                        best_score = score;
                        best_alignment = (
                            *start_in_off,
                            *start_su_off,
                            *end_in_off,
                            *end_su_off,
                            prefix_len,
                            suffix_len,
                            start_d,
                            end_d,
                            score,
                        );
                    }
                }
            }

            let (
                start_in_off,
                start_su_off,
                end_in_off,
                end_su_off,
                prefix_len,
                suffix_len,
                start_d,
                end_d,
                _,
            ) = best_alignment;

            let min_total_len = (input_lower.len() - start_in_off - end_in_off)
                .min(sugg_lower.len() - start_su_off - end_su_off);

            let actual_suffix = if prefix_len + suffix_len > min_total_len {
                min_total_len.saturating_sub(prefix_len)
            } else {
                suffix_len
            };

            let inp_start_pos = start_in_off + prefix_len;
            let sug_start_pos = start_su_off + prefix_len;
            let inp_end_pos = input_lower.len() - end_in_off - actual_suffix;
            let sug_end_pos = sugg_lower.len() - end_su_off - actual_suffix;

            let inp_remaining = inp_end_pos.saturating_sub(inp_start_pos);
            let sug_remaining = sug_end_pos.saturating_sub(sug_start_pos);

            let (mid_d, adjusted_end_d) = if inp_remaining == 0 && sug_remaining == 0 {
                (0, end_d)
            } else if (inp_remaining <= 1 && sug_remaining <= 1) && actual_suffix == 0 {
                let end_change = inp_remaining.max(sug_remaining) > 0;
                (0, if end_change { 1 } else { end_d })
            } else if inp_start_pos < inp_end_pos || sug_start_pos < sug_end_pos {
                let d = grapheme_damerau_levenshtein(
                    &input_lower[inp_start_pos.min(inp_end_pos)..inp_end_pos.max(inp_start_pos)],
                    &sugg_lower[sug_start_pos.min(sug_end_pos)..sug_end_pos.max(sug_start_pos)],
                    dl_buf,
                ) as i32;
                (d, end_d)
            } else {
                (0, end_d)
            };

            let span = Some((
                inp_start_pos.min(inp_end_pos),
                inp_end_pos.max(inp_start_pos),
            ));

            if mid_d > 0 {
                if prefix_len == 0 && actual_suffix > 0 {
                    let start_changes = 1;
                    let remaining_mid = (mid_d as usize).saturating_sub(start_changes);
                    (
                        start_d + start_changes,
                        remaining_mid as i32,
                        adjusted_end_d,
                        span,
                    )
                } else if actual_suffix == 0 && prefix_len > 0 {
                    let end_changes = 1;
                    let remaining_mid = (mid_d as usize).saturating_sub(end_changes);
                    (
                        start_d,
                        remaining_mid as i32,
                        adjusted_end_d + end_changes,
                        span,
                    )
                } else {
                    (start_d, mid_d, adjusted_end_d, span)
                }
            } else {
                (start_d, mid_d, adjusted_end_d, span)
            }
        };

    // Special case: when input or suggestion has duplicate graphemes at start/end that match
    let (start_dist, mid_dist, end_dist) =
        if !is_short && !input_lower.is_empty() && !sugg_lower.is_empty() {
            let adjusted_start = if start_dist > 0 && input_lower[0] == sugg_lower[0] {
                let sugg_has_dup = sugg_lower.len() > 1 && sugg_lower[0] == sugg_lower[1];
                let input_has_dup = input_lower.len() > 1 && input_lower[0] == input_lower[1];
                if sugg_has_dup || input_has_dup {
                    0
                } else {
                    start_dist
                }
            } else {
                start_dist
            };

            let adjusted_end = if end_dist > 0
                && !input_lower.is_empty()
                && !sugg_lower.is_empty()
                && input_lower[input_lower.len() - 1] == sugg_lower[sugg_lower.len() - 1]
            {
                let sugg_has_dup = sugg_lower.len() > 1
                    && sugg_lower[sugg_lower.len() - 1] == sugg_lower[sugg_lower.len() - 2];
                let input_has_dup = input_lower.len() > 1
                    && input_lower[input_lower.len() - 1] == input_lower[input_lower.len() - 2];
                if sugg_has_dup || input_has_dup {
                    0
                } else {
                    end_dist
                }
            } else {
                end_dist
            };

            let added_to_mid = (start_dist - adjusted_start) + (end_dist - adjusted_end);
            let adjusted_mid = if mid_dist < 0 {
                added_to_mid as i32
            } else {
                mid_dist + added_to_mid as i32
            };

            (adjusted_start, adjusted_mid, adjusted_end)
        } else {
            (start_dist, mid_dist, end_dist)
        };

    // A correction whose only difference at the first letter is its case (e.g.
    // typed lowercase, suggested with an upper-case initial) folds away to a
    // zero start distance above. Treat it like a start-position edit so it
    // carries the start penalty (#65) — but only when the case-folded
    // comparison found no real start edit, to avoid double counting.
    let first_letter_case_change = match (input_first, Graphemes::new(sugg_value).next()) {
        (Some(a), Some(b)) => a != b && folded(a) == folded(b),
        _ => false,
    };
    let start_dist = if first_letter_case_change && start_dist == 0 {
        1
    } else {
        start_dist
    };

    // The start and end anchors are the curve's own endpoints — `penalty_at(0)`
    // is `start_penalty` and `penalty_at(1)` is `end_penalty` by construction —
    // so these two are the same number curve or no curve.
    let penalty_start = if start_dist > 0 {
        reweight.start_penalty
    } else {
        0.0
    };
    // The middle is where a curve says something the three zones cannot: an
    // edit just inside the first character is nearly a start error and should
    // be priced like one, while an edit halfway along is the cheapest place a
    // word can go wrong. Price the middle edits where they actually landed —
    // the centre of the span the alignment found them in.
    let mid_rate = match mid_span {
        Some((lo, hi)) if !input_lower.is_empty() => {
            let centre = (lo + hi) as f32 / 2.0 / input_lower.len() as f32;
            reweight.penalty_at(centre)
        }
        // No alignment span: short words, and the middle distance the
        // duplicate-grapheme adjustment moves in from the edges. Nothing says
        // where those sat, so they keep the flat middle rate.
        _ => reweight.mid_penalty,
    };
    let penalty_mid = if mid_dist < 0 {
        -1.0
    } else {
        mid_rate * mid_dist as f32
    };
    let penalty_end = if end_dist > 0 {
        reweight.end_penalty
    } else {
        0.0
    };

    let raw = if sugg_value.chars().all(is_emoji) {
        0.0
    } else {
        penalty_start + penalty_end + penalty_mid.max(0.0)
    };

    // These penalties describe where a *typo* fell, and the distances above are
    // measured between two strings. When the error model holds an authored
    // whole-word correction — the `words.default.txt` format,
    // `misspelling:correct<TAB>weight` — those distances describe nothing: the
    // model charged (near) nothing for a substitution the strings say is twenty
    // edits, because it is one lexical entry and not twenty typos. Penalising
    // it by the distance buries an entry its author declared certain.
    //
    // So: if the model charged less per apparent edit than the cheapest
    // positional adjustment costs, the apparent edits are not edits, and there
    // is no position to adjust for. Ordinary typos, which any error model
    // charges more for than this, are untouched.
    let apparent_edits = start_dist + mid_dist.max(0) as usize + end_dist;
    let is_authored = match mutator_weight {
        Some(Weight(charged)) if apparent_edits > 0 => {
            charged / (apparent_edits as f32) < reweight.mid_penalty
        }
        _ => false,
    };

    if is_authored {
        return ReweightPenalties {
            start: 0.0,
            mid: 0.0,
            end: 0.0,
            additional_weight: Weight(0.0),
        };
    }

    ReweightPenalties {
        start: penalty_start,
        mid: penalty_mid,
        end: penalty_end,
        additional_weight: Weight(raw),
    }
}

/// Everything the search worker needs to price a candidate the way
/// `suggest_case` will price it afterwards: same case mutation, same penalty
/// function. The worker keys its n-best cutoff on these post-reweight weights;
/// keyed on raw path weights, the cutoff prunes candidates that reweighting
/// would have promoted into the n best (a candidate with final rank 12 could
/// be absent from an n-best=100 run because ~100 raw-cheaper candidates each
/// absorbed +10..+25 in penalties only after the search had already cut it).
#[derive(Clone)]
pub(crate) struct ReweightContext {
    input_lower: Vec<SmolStr>,
    input_first: Option<SmolStr>,
    mutation: CaseMutation,
    reweight: Option<ReweightingConfig>,
}

impl ReweightContext {
    fn new(
        original_input: &str,
        mutation: CaseMutation,
        reweight: Option<&ReweightingConfig>,
    ) -> Self {
        let lower = folded(original_input);
        ReweightContext {
            input_lower: Graphemes::new(&lower).map(SmolStr::from).collect(),
            input_first: Graphemes::new(original_input).next().map(SmolStr::from),
            mutation,
            reweight: reweight.cloned(),
        }
    }

    /// The reweight surcharge `suggest_case` will add to this candidate.
    pub(crate) fn additional_weight_for(
        &self,
        value: &str,
        mutator_weight: Weight,
        dl_buf: &mut Vec<usize>,
    ) -> Weight {
        let mutated;
        let value = match self.mutation {
            CaseMutation::FirstCaps => {
                mutated = upper_first(value);
                mutated.as_str()
            }
            CaseMutation::AllCaps => {
                mutated = upper_case(value);
                mutated.as_str()
            }
            CaseMutation::None => value,
        };
        let input_lower: Vec<&str> = self.input_lower.iter().map(|s| s.as_str()).collect();
        compute_reweight_penalties(
            &input_lower,
            self.input_first.as_deref(),
            value,
            Some(mutator_weight),
            self.reweight.as_ref(),
            dl_buf,
        )
        .additional_weight
    }
}

/// Apply case mutation and reweight penalties to each suggestion in-place.
///
/// Used by the `CaseMode::FirstResults` path, which returns suggestions
/// directly rather than folding them into a dedup map. Before this helper
/// existed the path skipped reweight entirely, producing zeroed reweight
/// values and unpenalised totals for hyphen/colon-containing inputs (#65).
fn apply_first_results_reweight(
    suggestions: &mut [Suggestion],
    typed: &str,
    mutation: crate::tokenizer::case_handling::CaseMutation,
    input_lower: &[&str],
    input_first: Option<&str>,
    reweight: Option<&ReweightingConfig>,
    dl_buf: &mut Vec<usize>,
) {
    use crate::tokenizer::case_handling::recase_form;

    for sugg in suggestions.iter_mut() {
        sugg.value = recase_form(sugg.value(), typed, mutation);

        let penalties = compute_reweight_penalties(
            input_lower,
            input_first,
            sugg.value(),
            sugg.weight_details.as_ref().map(|d| d.mutator_weight),
            reweight,
            dl_buf,
        );
        sugg.weight = sugg.weight + penalties.additional_weight;

        if let Some(ref mut details) = sugg.weight_details {
            details.reweight_start = penalties.start;
            details.reweight_mid = penalties.mid;
            details.reweight_end = penalties.end;
        }
    }
}

/// Re-apply `max_weight` and `beam` to reweighted suggestions.
///
/// Both limits are enforced during the search too, but on pre-reweight weights:
/// the in-search beam tracks a running `best_weight` that can be far above the
/// final best, and neither limit has seen the reweight penalties yet. Without
/// this pass a penalty can push a returned suggestion past `max_weight`, which
/// is the one number a caller can rely on to mean "no worse than this".
///
/// Matches FFI behaviour: beam is only honoured when strictly greater than
/// `Weight::ZERO`.
///
/// Suggestions that are a case-only variant of the input (their lower-cased
/// value equals `input_lower`) are never dropped: the case reweight penalty can
/// push the correct recapitalisation past a limit, and dropping it would lose
/// the right answer (#65).
fn apply_weight_limits(out: &mut Vec<Suggestion>, config: &SpellerConfig, input_lower: &str) {
    let beam_threshold = config
        .beam
        .filter(|beam| *beam > Weight::ZERO)
        .zip(out.first().map(Suggestion::weight))
        .map(|(beam, best)| best + beam);

    if beam_threshold.is_none() && config.max_weight.is_none() {
        return;
    }

    out.retain(|s| {
        // The case-only exemption protects a correction differing from the
        // input by case alone -- `amerik` -> `Amerik` -- from the beam, which
        // is relative to the best candidate and can prune it for being the
        // only thing found.
        //
        // It must not extend to max_weight. That is an absolute barrier, and a
        // lexicon uses it to mark forms never-suggest: GiellaLT prices
        // +Use/SpellNoSugg and its siblings in the thousands precisely so they
        // fall outside it. Exempting case variants let those forms back in
        // through the side door -- South Sámi offers `ennh` -> `ENNH` at
        // weight 10025 against a ceiling of 10000, and since they sort last,
        // no recall measurement ever noticed.
        let under_ceiling = config.max_weight.is_none_or(|max| s.weight() <= max);
        let within_beam = beam_threshold.is_none_or(|threshold| s.weight() <= threshold);

        under_ceiling && (within_beam || folded(s.value()) == input_lower)
    });
}

/// Temporary struct to store weight details during suggestion generation
#[derive(Clone, Debug)]
struct SuggestionData {
    lexicon_weight: Weight,
    mutator_weight: Weight,
    reweight_start: f32,
    reweight_mid: f32,
    reweight_end: f32,
}

/// Controls whether morphological tags are preserved in FST output.
///
/// When traversing an FST, epsilon transitions can either preserve their symbols
/// (keeping morphological tags like "+V", "+Noun", etc.) or convert them to true
/// epsilons (stripping the tags from the output).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// Strip morphological tags from output.
    ///
    /// Used for spelling correction where you want clean word forms without tags.
    /// Example: "run" instead of "run+V+PresPartc"
    WithoutTags,

    /// Keep morphological tags in output.
    ///
    /// Used for morphological analysis where you want to see the linguistic structure.
    /// Example: "run+V+PresPartc" instead of "run"
    WithTags,
}

/// configurable extra penalties for edit distance
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ReweightingConfig {
    #[serde(default = "default_start_penalty")]
    #[serde(alias = "start_penalty")]
    pub start_penalty: f32,
    #[serde(default = "default_end_penalty")]
    #[serde(alias = "end_penalty")]
    pub end_penalty: f32,
    #[serde(default = "default_mid_penalty")]
    #[serde(alias = "mid_penalty")]
    pub mid_penalty: f32,
    /// how sharply the start and end penalties fall away into the word
    ///
    /// Without this the three penalties describe three zones with hard edges:
    /// the first character costs `start_penalty`, the last costs
    /// `end_penalty`, and everything between costs `mid_penalty`, so an error
    /// at the second character of a long word is priced identically to one
    /// dead in the middle. Measured over real misspelling corpora that is not
    /// what errors do — the error density climbs smoothly out of the first
    /// character and only reaches its floor around a third of the way in.
    ///
    /// With `Some(k)` the same three numbers are read as anchors on a curve
    ///
    /// ```text
    /// penalty(r) = mid + (start - mid) * (1 - r)^k + (end - mid) * r^k
    /// ```
    ///
    /// where `r` is the error's position relative to word length. The anchors
    /// stay exact — `penalty(0.0) == start_penalty` and
    /// `penalty(1.0) == end_penalty` — so `k` only decides how quickly the
    /// interior settles to `mid_penalty`. A large `k` recovers the hard-edged
    /// zones; fitting the curve to eleven misspelling corpora across four
    /// language families puts `k` at about 5.
    ///
    /// `None`, the default, keeps the three-zone behaviour exactly.
    #[serde(default)]
    pub curve: Option<f32>,
}

impl Default for ReweightingConfig {
    fn default() -> Self {
        Self::default_const()
    }
}

impl ReweightingConfig {
    pub const fn default_const() -> Self {
        Self {
            start_penalty: 10.0,
            end_penalty: 10.0,
            mid_penalty: 5.0,
            curve: None,
        }
    }

    /// What an error at relative position `r` in `0.0..=1.0` costs.
    ///
    /// With no curve configured every interior position costs `mid_penalty` —
    /// the flat middle zone the three penalties have always described.
    fn penalty_at(&self, r: f32) -> f32 {
        let Some(k) = self.curve else {
            return self.mid_penalty;
        };
        // A non-positive or non-finite exponent has no reading as "how fast
        // the anchors decay", so it means no curve rather than a penalty that
        // comes out negative or NaN.
        if k <= 0.0 || !k.is_finite() {
            return self.mid_penalty;
        }
        let r = r.clamp(0.0, 1.0);
        self.mid_penalty
            + (self.start_penalty - self.mid_penalty) * (1.0 - r).powf(k)
            + (self.end_penalty - self.mid_penalty) * r.powf(k)
    }
}

const fn default_start_penalty() -> f32 {
    10.0
}

const fn default_end_penalty() -> f32 {
    10.0
}

const fn default_mid_penalty() -> f32 {
    5.0
}

/// finetuning configuration of the spelling correction algorithms
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct SpellerConfig {
    /// upper limit for suggestions given
    #[serde(default = "default_n_best")]
    #[serde(alias = "n_best")]
    pub n_best: Option<usize>,
    /// upper limit for weight of any suggestion
    #[serde(default = "default_max_weight")]
    #[serde(alias = "max_weight")]
    pub max_weight: Option<Weight>,
    /// weight distance between best suggestion and worst
    #[serde(default = "default_beam")]
    pub beam: Option<Weight>,
    /// extra penalties for different edit distance type errors
    #[serde(default = "default_reweight")]
    pub reweight: Option<ReweightingConfig>,
    /// whether we try to recase mispelt word before other suggestions
    #[serde(default = "default_recase")]
    pub recase: bool,
    /// used when suggesting unfinished word parts
    #[serde(default)]
    #[serde(alias = "completion_marker")]
    pub completion_marker: Option<String>,
    /// whether the suggestion search orders itself by the A* heuristic
    ///
    /// The heuristic is admissible, so switching it off changes how long the
    /// search runs, not what it finds. It is here as an escape hatch, and so a
    /// test can assert the two orders agree; leave it on.
    #[serde(default = "default_astar_lookahead")]
    #[serde(alias = "astar_lookahead")]
    pub astar_lookahead: bool,
    /// whether the suggestion search walks states rather than paths
    ///
    /// With this off the search re-walks every path that leads to a given
    /// search state, which for a determinised ("expanded") error model is
    /// roughly one path per state, and for a compact one — a plain union of
    /// components, 19x smaller on disk — is combinatorially many. Two paths
    /// that arrive at the same state having spelled the same output are
    /// interchangeable, so keeping only the cheapest changes what the search
    /// costs, not what it finds. It is here as an escape hatch; leave it on.
    #[serde(default = "default_search_dedup")]
    #[serde(alias = "search_dedup")]
    pub search_dedup: bool,
    /// whether the suggestion search determinises the error model as it goes
    ///
    /// An error model built as a plain union of components offers several
    /// routes carrying one and the same `input:output` label sequence, so the
    /// search stands in several model states at once for one partial
    /// correction and pays the whole product walk once per state. With this on
    /// it walks interned *subsets* of model states instead — the standard
    /// weighted subset construction, built lazily and memoised — which merges
    /// those routes back together. The merged arc weight is the minimum over
    /// the routes it stands for, so this changes what the search costs, not
    /// what it finds. A model that was determinised before it shipped produces
    /// singleton subsets and is unaffected. It is here as an escape hatch;
    /// leave it on.
    #[serde(default = "default_mutator_subsets")]
    #[serde(alias = "mutator_subsets")]
    pub mutator_subsets: bool,
    /// how many nodes the suggestion search may pop before it settles for what
    /// it has found
    ///
    /// `None`, the default, means unlimited: the search runs until the weight
    /// cutoff prunes every open node, which is exact and unbounded. A word with
    /// no correction anywhere near it never fills the n-best heap, so nothing
    /// tightens the cutoff below `max_weight` and the search sweeps everything
    /// the two transducers can reach between them. An error model that allows
    /// three edits turns that into seconds for a single word.
    ///
    /// `Some(n)` bounds the *work* rather than the weight. The search is
    /// best-first, so it spends the budget on the most promising nodes first
    /// and stopping is an anytime cut: every correction already found is
    /// cheaper than anything left in the queue, so what a stop costs is the
    /// dear tail, not the answer. The stop is recorded — a `tracing::debug!`
    /// line, and a counter in the `DIVVUNSPELL_SEARCH_STATS` report — because a
    /// truncated search that reports like an exhausted one is a bug that hides
    /// itself.
    ///
    /// The budget is per search, and a word whose casing is ambiguous is
    /// searched once per case variant.
    #[serde(default = "default_search_budget")]
    #[serde(alias = "search_budget")]
    pub search_budget: Option<u64>,
    /// what to charge for putting a space back into a run-together word
    ///
    /// `Some(w)` offers `left right` wherever the lexicon accepts both halves
    /// of the input on their own, weighted `w` plus the halves' lexicon
    /// weights. No path through a lexicon spells a space, so this is the one
    /// correction the search itself can never reach. `None`, the default,
    /// switches it off. Halves shorter than two graphemes are not offered, and
    /// only one split point per word is tried.
    #[serde(default = "default_word_split_weight")]
    #[serde(alias = "word_split_weight")]
    pub word_split_weight: Option<Weight>,
    /// what to charge for an exact lexicon form one separator edit away
    ///
    /// `Some(w)` probes the lexicon directly after inserting, deleting, or
    /// replacing one non-leading separator. This recovers punctuation and
    /// compound-boundary corrections that an error model may deliberately
    /// exclude from its alphabet. `None`, the default, switches it off.
    #[serde(default = "default_boundary_edit_weight")]
    pub boundary_edit_weight: Option<Weight>,
    /// what to charge for starting a capitalised lexicon form from a
    /// lower-case letter
    ///
    /// `Some(w)` lets the suggestion search, before it has written anything,
    /// match a lower-case letter from the error model against the lexicon's
    /// upper-case one, for `w` on top of the edits. That reaches a proper
    /// noun typed in lower case and misspelt besides (`skotlánda` →
    /// `Skottlánda`), and, through the lower-cased variant of a capitalised
    /// input, one whose first letter was mistyped (`Ufuohtá` → `Ofuohtá`):
    /// corrections an error model without upper-case letters cannot make.
    /// `None`, the default, switches it off.
    #[serde(default = "default_initial_case_weight")]
    pub initial_case_weight: Option<Weight>,
    /// whether to output detailed weight information (not serialized)
    #[serde(skip)]
    pub verbose: bool,
}

/// The configuration a call that supplies none falls back to, when the speller
/// carries no bundled config of its own.
static DEFAULT_CONFIG: SpellerConfig = SpellerConfig::default();

impl SpellerConfig {
    /// create a default configuration with following values:
    /// * n_best = 10
    /// * max_weight = 10000
    /// * beam = None
    /// * reweight = default (c.f. ReweightingConfig::default())
    /// * recase = true
    /// * astar_lookahead = false
    /// * search_budget = None
    /// * word_split_weight = None
    /// * boundary_edit_weight = None
    /// * initial_case_weight = None
    /// * verbose = false
    pub const fn default() -> SpellerConfig {
        SpellerConfig {
            n_best: default_n_best(),
            max_weight: default_max_weight(),
            beam: default_beam(),
            reweight: default_reweight(),
            recase: default_recase(),
            completion_marker: None,
            astar_lookahead: default_astar_lookahead(),
            search_dedup: default_search_dedup(),
            mutator_subsets: default_mutator_subsets(),
            search_budget: default_search_budget(),
            word_split_weight: default_word_split_weight(),
            boundary_edit_weight: default_boundary_edit_weight(),
            initial_case_weight: default_initial_case_weight(),
            verbose: false,
        }
    }
}

const fn default_n_best() -> Option<usize> {
    Some(10)
}

const fn default_max_weight() -> Option<Weight> {
    Some(Weight(10000.0))
}

const fn default_beam() -> Option<Weight> {
    None
}

const fn default_reweight() -> Option<ReweightingConfig> {
    Some(ReweightingConfig::default_const())
}

const fn default_recase() -> bool {
    true
}

// Off by default: the giella spellers are weight-pushed to the initial state,
// which makes distance-to-final identically zero — the precompute (~250 ms and
// a large transient allocation per transducer) buys nothing there, and
// divvunspell runs on memory-constrained mobile devices. Enable for transducers
// that carry weight toward their finals.
const fn default_astar_lookahead() -> bool {
    false
}

// On: it costs one hash of the search state per node and saves re-walking
// every path into that state. Even a determinised error model repeats a third
// to three quarters of its pops without it.
const fn default_search_dedup() -> bool {
    true
}

// On: a determinised error model produces singleton subsets and pays only a
// memo lookup per node, and a compact one — the same relation left as a union
// of components, 19x smaller on disk — stops paying for its own
// non-determinism.
const fn default_mutator_subsets() -> bool {
    true
}

// Off by default: a budget trades exactness for a bound on how long a word may
// take, and only the caller knows whether it is answering a keystroke or
// checking a corpus. Unset, the search behaves exactly as it did before there
// was a budget to set.
const fn default_search_budget() -> Option<u64> {
    None
}

// Off by default: what a space should cost against an ordinary correction
// depends on the language model behind it.
const fn default_word_split_weight() -> Option<Weight> {
    None
}

const fn default_boundary_edit_weight() -> Option<Weight> {
    None
}

const fn default_initial_case_weight() -> Option<Weight> {
    None
}

/// Separators worth offering when one is missing. Commas and sentence
/// punctuation are deletion/replacement sources below, but are not inserted
/// into the middle of otherwise ordinary words.
const INSERTABLE_BOUNDARIES: [&str; 3] = ["-", ":", " "];

fn is_boundary_grapheme(grapheme: &str) -> bool {
    matches!(
        grapheme,
        "-" | ":" | " " | "," | "." | "–" | "—" | "'" | "’"
    )
}

fn replace_range(word: &str, start: usize, end: usize, replacement: &str) -> SmolStr {
    let mut out = String::with_capacity(word.len() + replacement.len());
    out.push_str(&word[..start]);
    out.push_str(replacement);
    out.push_str(&word[end..]);
    SmolStr::from(out)
}

/// Exact strings one separator edit away from `word`.
///
/// Besides a single insertion/deletion/replacement, a contiguous punctuation
/// run may be deleted as one unit. Tokenisers commonly hand a speller a whole
/// trailing `...`; requiring three independent edits just to remove one run
/// makes the underlying one-letter correction unreachable.
fn boundary_variants(word: &str) -> Vec<SmolStr> {
    let mut graphemes = Vec::new();
    let mut offset = 0;
    for grapheme in Graphemes::new(word) {
        let start = offset;
        offset += grapheme.len();
        graphemes.push((start, offset, grapheme));
    }

    let mut variants = HashSet::new();

    // No leading separator probes: a leading dash/apostrophe belongs to
    // tokenisation, while the useful abbreviation and compound boundaries are
    // internal or final.
    for at in 1..=graphemes.len() {
        let left_is_boundary = is_boundary_grapheme(graphemes[at - 1].2);
        let right_is_boundary = graphemes
            .get(at)
            .is_some_and(|(_, _, grapheme)| is_boundary_grapheme(grapheme));
        if left_is_boundary || right_is_boundary {
            continue;
        }

        let byte = graphemes[at - 1].1;
        for boundary in INSERTABLE_BOUNDARIES {
            variants.insert(replace_range(word, byte, byte, boundary));
        }
    }

    let mut at = 0;
    while at < graphemes.len() {
        let (start, end, grapheme) = graphemes[at];
        if !is_boundary_grapheme(grapheme) {
            at += 1;
            continue;
        }

        variants.insert(replace_range(word, start, end, ""));
        for boundary in INSERTABLE_BOUNDARIES {
            if boundary != grapheme {
                variants.insert(replace_range(word, start, end, boundary));
            }
        }

        let mut run_end = at + 1;
        while run_end < graphemes.len() && is_boundary_grapheme(graphemes[run_end].2) {
            run_end += 1;
        }
        if run_end > at + 1 {
            variants.insert(replace_range(word, start, graphemes[run_end - 1].1, ""));
        }
        at = run_end;
    }

    let mut variants: Vec<_> = variants.into_iter().collect();
    variants.sort();
    variants
}

/// Neither half of a split may be shorter than this. A lexicon that accepts
/// single letters as words would otherwise split beside every first letter.
const MIN_SPLIT_HALF_GRAPHEMES: usize = 2;

/// Every way of cutting `word` in two at a grapheme boundary, halves shorter
/// than [`MIN_SPLIT_HALF_GRAPHEMES`] excluded.
fn split_points(word: &str) -> impl Iterator<Item = (&str, &str)> {
    // Graphemes partition the string, so accumulating their lengths lands
    // exactly on each boundary.
    let mut boundaries = Vec::new();
    let mut offset = 0;
    for grapheme in Graphemes::new(word) {
        offset += grapheme.len();
        boundaries.push(offset);
    }

    let count = boundaries.len();
    boundaries
        .into_iter()
        .take(count.saturating_sub(MIN_SPLIT_HALF_GRAPHEMES))
        .skip(MIN_SPLIT_HALF_GRAPHEMES - 1)
        .map(|at| word.split_at(at))
}

/// Re-case one half of a split the way the input had that half: the lexicon
/// answers about the form it knows, usually the lower-case one.
fn recase_split_half(accepted: SmolStr, typed: &str, mutation: CaseMutation) -> SmolStr {
    match mutation {
        CaseMutation::AllCaps => upper_case(&accepted),
        _ => match starts_upper_case(typed) {
            true => upper_first(&accepted),
            false => accepted,
        },
    }
}

/// What a correction found by a direct lexicon walk pays for changing case.
///
/// The walk bypasses the error model, but correcting case is still an edit.
/// Charge twice the configured middle surcharge; the default is 10, matching an
/// ordinary one-grapheme substitution in the standard error model. Retain that
/// default raw charge when positional reweighting itself is disabled.
fn direct_case_weight(config: &SpellerConfig) -> Weight {
    Weight(
        config
            .reweight
            .as_ref()
            .map_or(ReweightingConfig::default_const().mid_penalty, |reweight| {
                reweight.mid_penalty
            })
            * 2.0,
    )
}

/// Fold corrections produced outside the error-model search into its
/// suggestions, then re-apply the order and limits.
///
/// `out` is already ordered and cut to `n_best`, so an added candidate can only
/// displace a suggestion dearer than itself.
fn merge_extra_suggestions(
    out: &mut Vec<Suggestion>,
    additions: Vec<Suggestion>,
    config: &SpellerConfig,
    input_lower: &str,
) {
    for addition in additions {
        // The same string can arrive from the search and an external producer.
        // Strictly cheaper wins; on a tie the searched suggestion keeps its
        // path details and, for a phrase, its unmarked whole-word status.
        match out.iter().position(|s| s.value == addition.value) {
            Some(at) if out[at].weight > addition.weight => out[at] = addition,
            Some(_) => {}
            None => out.push(addition),
        }
    }

    out.sort();
    if let Some(n_best) = config.n_best {
        out.truncate(n_best);
    }
    apply_weight_limits(out, config, input_lower);
}

/// FST-based spell checker and morphological analyzer.
///
/// This trait provides methods for spell checking and morphological analysis
/// using finite-state transducers. The same FST traversal logic is used for both
/// operations - the difference is controlled by the `OutputMode`:
///
/// - `OutputMode::WithoutTags` strips morphological tags (for spelling correction)
/// - `OutputMode::WithTags` preserves morphological tags (for morphological analysis)
pub trait Speller {
    /// Check if the word is correctly spelled
    #[must_use]
    fn is_correct(self: Arc<Self>, word: &str) -> bool;

    /// Check if word is correctly spelled with config (handles recasing, etc.)
    #[must_use]
    fn is_correct_with_config(self: Arc<Self>, word: &str, config: &SpellerConfig) -> bool;

    /// Generate suggestions or analyses for a word.
    ///
    /// Suggestions are composed (NFC), but for the letters that are in `word`:
    /// those are as they are there.
    #[must_use]
    fn suggest(self: Arc<Self>, word: &str) -> Vec<Suggestion>;

    /// Generate suggestions with config options (recasing, reweighting, etc.)
    #[must_use]
    fn suggest_with_config(self: Arc<Self>, word: &str, config: &SpellerConfig) -> Vec<Suggestion>;

    /// Analyze the input word form.
    ///
    /// Performs lexicon-only traversal (no error model) to get morphological analyses
    /// of exactly what was typed. Does not generate spelling corrections.
    #[must_use]
    fn analyze_input(self: Arc<Self>, word: &str) -> Vec<Suggestion>;

    /// Analyze input word form with config options.
    #[must_use]
    fn analyze_input_with_config(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
    ) -> Vec<Suggestion>;

    /// Get lexicon weight for a word form (lexicon-only traversal).
    ///
    /// Returns the weight of the best analysis using only the lexicon FST.
    /// If the word is not in the lexicon, returns Weight(0.0).
    /// Useful for separating lexicon vs mutator contributions to total weight.
    #[must_use]
    fn get_lexicon_weight(self: Arc<Self>, word: &str) -> Weight {
        self.get_lexicon_weight_with_config(word, &SpellerConfig::default())
    }

    /// Get lexicon weight with custom config.
    ///
    /// Default implementation returns Weight(0.0) to preserve API compatibility.
    /// Override this method if you want to provide lexicon weight analysis.
    #[must_use]
    fn get_lexicon_weight_with_config(
        self: Arc<Self>,
        _word: &str,
        _config: &SpellerConfig,
    ) -> Weight {
        Weight(0.0)
    }

    /// Analyze the suggested word forms.
    ///
    /// Generates spelling corrections using the error model, then returns them with
    /// morphological tags preserved (equivalent to `suggest(word, OutputMode::WithTags)`).
    #[must_use]
    fn analyze_output(self: Arc<Self>, word: &str) -> Vec<Suggestion>;

    /// Analyze suggested word forms with config options.
    #[must_use]
    fn analyze_output_with_config(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
    ) -> Vec<Suggestion>;

    /// Create suggestion list and use their analyses for filtering.
    ///
    /// Gets spelling corrections, analyzes each one, and filters based on
    /// morphological analysis results.
    #[must_use]
    fn analyze_suggest(self: Arc<Self>, word: &str) -> Vec<Suggestion>;

    /// Create suggestion list and use analyses for filtering with config.
    #[must_use]
    fn analyze_suggest_with_config(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
    ) -> Vec<Suggestion>;

    /// Forward generation: produce every inflected surface form whose
    /// **output-tape prefix** equals `lemma`.
    ///
    /// The inverse direction of [`analyze_input`](Self::analyze_input):
    /// where `analyze_input("dieđaheami")` returns the analysis
    /// `"dieđahit+V+Action+Acc+Sg"`, `generate("dieđahit")` returns
    /// `[("dieđahit","+V+Inf"), ("dieđaheami","+V+Action+Acc+Sg"), …]`.
    ///
    /// Default implementation returns an empty Vec to preserve API
    /// compatibility for custom `Speller` impls. `HfstSpeller`
    /// overrides with the real walker.
    #[must_use]
    fn generate(self: Arc<Self>, _lemma: &str) -> Vec<crate::generator::GenerationResult> {
        Vec::new()
    }

    /// Forward generation with config options.
    #[must_use]
    fn generate_with_config(
        self: Arc<Self>,
        _lemma: &str,
        _config: &crate::generator::GeneratorConfig,
    ) -> Vec<crate::generator::GenerationResult> {
        Vec::new()
    }
}

impl<T, U> Speller for HfstSpeller<T, U>
where
    T: Transducer + Send,
    U: Transducer + Send,
{
    #[allow(clippy::wrong_self_convention)]
    fn is_correct_with_config(self: Arc<Self>, word: &str, config: &SpellerConfig) -> bool {
        use crate::tokenizer::case_handling::*;

        if word.len() == 0 {
            return true;
        }

        // Check if there are zero letters in the word according to
        // Unicode letter category
        if word.chars().all(|c| !GeneralCategory::of(c).is_letter()) {
            return true;
        }

        let words = if config.recase {
            let variants = word_variants(word);
            variants.words
        } else {
            vec![]
        };
        tracing::debug!(
            "is_correct_with_config: ‘{}’ ~ {:?}?; config: {:?}",
            word,
            words,
            config
        );
        for word in std::iter::once(word.into()).chain(words.into_iter()) {
            let worker = SpellerWorker::new(
                self.clone(),
                self.read(&word),
                config,
                OutputMode::WithoutTags,
            );

            if worker.is_correct() {
                return true;
            }
        }

        false
    }

    #[inline]
    fn is_correct(self: Arc<Self>, word: &str) -> bool {
        Arc::clone(&self).is_correct_with_config(word, self.default_config())
    }

    #[inline]
    fn suggest(self: Arc<Self>, word: &str) -> Vec<Suggestion> {
        Arc::clone(&self).suggest_with_config(word, self.default_config())
    }

    fn suggest_with_config(self: Arc<Self>, word: &str, config: &SpellerConfig) -> Vec<Suggestion> {
        self._suggest_with_config(word, config, OutputMode::WithoutTags)
    }

    fn analyze_input_with_config(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
    ) -> Vec<Suggestion> {
        if word.is_empty() {
            return vec![];
        }

        let worker =
            SpellerWorker::new(self.clone(), self.read(word), config, OutputMode::WithTags);

        tracing::trace!("Beginning analyze_input with config");
        worker.analyze()
    }

    #[inline]
    fn analyze_input(self: Arc<Self>, word: &str) -> Vec<Suggestion> {
        Arc::clone(&self).analyze_input_with_config(word, self.default_config())
    }

    #[inline]
    fn get_lexicon_weight(self: Arc<Self>, word: &str) -> Weight {
        Arc::clone(&self).get_lexicon_weight_with_config(word, self.default_config())
    }

    fn get_lexicon_weight_with_config(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
    ) -> Weight {
        if word.is_empty() {
            return Weight(0.0);
        }

        // Analyze output form using lexicon-only traversal (without error model)
        // This gives us the weight from the lexicon/acceptor alone
        let non_verbose_config = SpellerConfig {
            verbose: false,
            ..config.clone()
        };
        let worker = SpellerWorker::new(
            self.clone(),
            self.read(word),
            &non_verbose_config,
            OutputMode::WithoutTags,
        );

        worker.accepting_weight().unwrap_or(Weight(0.0))
    }

    fn analyze_output_with_config(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
    ) -> Vec<Suggestion> {
        self._suggest_with_config(word, config, OutputMode::WithTags)
    }

    #[inline]
    fn analyze_output(self: Arc<Self>, word: &str) -> Vec<Suggestion> {
        Arc::clone(&self).analyze_output_with_config(word, self.default_config())
    }

    fn analyze_suggest_with_config(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
    ) -> Vec<Suggestion> {
        let mut suggs = self.clone().suggest_with_config(word, config);
        suggs.retain(|sugg| {
            tracing::trace!("suggestion {}", sugg.value);
            let analyses = self
                .clone()
                .analyze_input_with_config(sugg.value.as_str(), config);
            let mut all_filtered = true;
            for analysis in analyses {
                tracing::trace!("-> {}", analysis.value);
                if !analysis.value.contains("+Spell/NoSugg") {
                    all_filtered = false;
                } else {
                    tracing::trace!("filtering=?");
                }
            }
            !all_filtered
        });
        suggs
    }

    #[inline]
    fn analyze_suggest(self: Arc<Self>, word: &str) -> Vec<Suggestion> {
        Arc::clone(&self).analyze_suggest_with_config(word, self.default_config())
    }

    fn generate_with_config(
        self: Arc<Self>,
        lemma: &str,
        config: &crate::generator::GeneratorConfig,
    ) -> Vec<crate::generator::GenerationResult> {
        if lemma.is_empty() {
            return Vec::new();
        }
        crate::generator::generate_from_lexicon(self.lexicon(), lemma, config)
    }

    #[inline]
    fn generate(self: Arc<Self>, lemma: &str) -> Vec<crate::generator::GenerationResult> {
        self.generate_with_config(lemma, &crate::generator::GeneratorConfig::default())
    }
}

/// The symbols an `@_UNKNOWN_@` on the mutator's output tape can stand for.
///
/// The marker denotes "some symbol outside the mutator's alphabet", so the
/// candidates are exactly the lexicon's symbols that the mutator's alphabet
/// does not name — the same set HFST's harmonisation expands an unknown
/// against when it composes two transducers, computed here once because the
/// speller composes them on the fly instead.
///
/// `alphabet_translator` maps every mutator symbol to its lexicon counterpart,
/// so its image is precisely the part of the lexicon alphabet the mutator can
/// write literally. Epsilon, flag diacritics and the lexicon's own wildcard
/// markers are not symbols a correction can contain and are excluded with it.
fn build_unknown_output_domain<U>(
    lexicon: &U,
    alphabet_translator: &[SymbolNumber],
) -> Vec<SymbolNumber>
where
    U: Transducer,
{
    let alphabet = lexicon.alphabet();
    let symbol_count = alphabet.key_table().len();

    let mut named_by_mutator = vec![false; symbol_count];
    for sym in alphabet_translator {
        if let Some(slot) = named_by_mutator.get_mut(sym.0 as usize) {
            *slot = true;
        }
    }

    (1..symbol_count)
        .map(|i| SymbolNumber(i as u16))
        .filter(|sym| !named_by_mutator[sym.0 as usize])
        .filter(|sym| !alphabet.is_flag(*sym))
        .filter(|sym| Some(*sym) != alphabet.identity() && Some(*sym) != alphabet.unknown())
        .collect()
}

/// The other-case counterpart of every single-letter lexicon symbol that has
/// one in the lexicon, indexed by lexicon symbol: upper case for a lower-case
/// letter, lower case for an upper-case one.
fn build_case_maps<U>(lexicon: &U) -> (Vec<Option<SymbolNumber>>, Vec<Option<SymbolNumber>>)
where
    U: Transducer,
{
    let alphabet = lexicon.alphabet();
    let lookup = alphabet.string_to_symbol();
    let counterpart = |key: &SmolStr, lower: bool| {
        let mut chars = key.chars();
        let c = chars.next()?;
        let cased = match lower {
            true => c.is_lowercase(),
            false => c.is_uppercase(),
        };
        if chars.next().is_some() || !cased {
            return None;
        }
        let other: String = match lower {
            true => c.to_uppercase().collect(),
            false => c.to_lowercase().collect(),
        };
        lookup.get(other.as_str()).copied()
    };
    let keys = alphabet.key_table();
    (
        keys.iter().map(|key| counterpart(key, true)).collect(),
        keys.iter().map(|key| counterpart(key, false)).collect(),
    )
}

/// A determinisation warmed up past this many subsets is dropped rather than
/// handed back to the pool.
///
/// The reachable determinisation of a real error model settles in the low
/// thousands, so only a transducer whose subsets keep diverging gets here — and
/// there the memo is not earning the memory it holds.
const SUBSET_POOL_LIMIT: usize = 1 << 16;

/// The most entries a search's tables may have room for and still be kept
/// for the next search: a few megabytes. A word that ran into its search
/// budget grows them far past this, and its tables go.
const SCRATCH_POOL_LIMIT: usize = 1 << 18;

#[derive(Debug)]
pub struct HfstSpeller<T, U>
where
    T: Transducer,
    U: Transducer,
{
    mutator: T,
    lexicon: U,
    alphabet_translator: Vec<SymbolNumber>,
    /// The error model's symbol for each lexicon symbol.
    mutator_of: Vec<SymbolNumber>,
    /// What each lexicon symbol writes.
    texts: Texts,
    unknown_output_domain: Vec<SymbolNumber>,
    /// The upper-case counterpart of each lexicon symbol that is a lower-case
    /// letter, where the lexicon has one.
    upper_of: Vec<Option<SymbolNumber>>,
    /// The lower-case counterpart of each lexicon symbol that is an upper-case
    /// letter, where the lexicon has one.
    lower_of: Vec<Option<SymbolNumber>>,
    /// The lexicon's flag diacritic operations by symbol, for a lookup by
    /// index on every flag arc the search crosses.
    flag_operations: Vec<Option<FlagDiacriticOperation>>,
    /// The configuration the archive this speller came out of shipped with, if
    /// any. Every call that supplies no config of its own runs with it instead
    /// of the built-in defaults — the tuned numbers a language's maintainers
    /// measured are otherwise dead weight in a client that never names them.
    bundled_config: Option<SpellerConfig>,
    /// Error-model determinisations warmed up by earlier searches.
    ///
    /// Nothing one holds depends on the word that built it, so determinising is
    /// work done once for the speller rather than once per word — and the
    /// reachable determinisation is a few thousand subsets against however many
    /// words a run checks. A search takes one out and puts it back, which keeps
    /// every lookup inside the search lock-free: the lock is touched twice per
    /// word, not once per node. Passing them round a pool rather than sharing
    /// one is what buys that, at the price of warming up once per thread.
    subset_pool: parking_lot::Mutex<Vec<subset::MutatorSubsets>>,
    /// Search tables kept between searches, so they keep their capacity.
    scratch_pool: parking_lot::Mutex<Vec<worker::SearchScratch>>,
    /// Whether a search has started, after which the lexicon's least arc
    /// weight is worth finding. See [`Self::lexicon_least_arc_weight`].
    searched: std::sync::atomic::AtomicBool,
}

impl<T, U> HfstSpeller<T, U>
where
    T: Transducer,
    U: Transducer,
{
    /// create new speller from two automata
    pub fn new(mutator: T, lexicon: U) -> Arc<HfstSpeller<T, U>> {
        Self::new_with_bundled_config(mutator, lexicon, None)
    }

    /// create new speller from two automata and the config its archive bundled
    ///
    /// Calls that name a config of their own still use that one; the bundled
    /// config only replaces the built-in defaults. See [`Self::default_config`].
    pub fn new_with_bundled_config(
        mutator: T,
        mut lexicon: U,
        bundled_config: Option<SpellerConfig>,
    ) -> Arc<HfstSpeller<T, U>> {
        let alphabet_translator = lexicon.alphabet_mut().create_translator_from(&mutator);
        let unknown_output_domain = build_unknown_output_domain(&lexicon, &alphabet_translator);
        let (upper_of, lower_of) = build_case_maps(&lexicon);
        let own = mutator.alphabet();
        let unknown = own.unknown().unwrap_or(SymbolNumber::ZERO);
        let mutator_of = (lexicon.alphabet().key_table().iter())
            .map(|text| own.string_to_symbol().get(text).copied().unwrap_or(unknown))
            .collect();
        let texts = (lexicon.alphabet().key_table().iter())
            .map(|text| nfd(text).into())
            .collect();
        let operations = lexicon.alphabet().operations();
        let mut flag_operations = vec![
            None;
            operations
                .keys()
                .map(|s| s.0 as usize + 1)
                .max()
                .unwrap_or(0)
        ];
        for (symbol, op) in operations {
            flag_operations[symbol.0 as usize] = Some(*op);
        }

        Arc::new(HfstSpeller {
            mutator,
            lexicon,
            alphabet_translator,
            mutator_of,
            texts,
            unknown_output_domain,
            upper_of,
            lower_of,
            flag_operations,
            bundled_config,
            subset_pool: parking_lot::Mutex::new(Vec::new()),
            scratch_pool: parking_lot::Mutex::new(Vec::new()),
            searched: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The config the speller's archive bundled, if it bundled one.
    pub fn bundled_config(&self) -> Option<&SpellerConfig> {
        self.bundled_config.as_ref()
    }

    /// The config a call that supplies none runs with: the bundled one where
    /// the archive shipped one, else the built-in defaults.
    pub fn default_config(&self) -> &SpellerConfig {
        self.bundled_config.as_ref().unwrap_or(&DEFAULT_CONFIG)
    }

    /// Borrow a determinisation of the error model, warmed up by an earlier
    /// search where one is going spare.
    ///
    /// `None` when the model is one the construction cannot handle, which the
    /// caller answers by walking it as an NFA.
    pub(crate) fn take_subsets(&self, track_distance: bool) -> Option<subset::MutatorSubsets> {
        let taken = {
            let mut pool = self.subset_pool.lock();
            pool.iter()
                .position(|s| s.tracks_distance() == track_distance)
                .map(|at| pool.swap_remove(at))
        };

        match taken {
            Some(subsets) => Some(subsets),
            None => subset::MutatorSubsets::new(&self.mutator, track_distance),
        }
    }

    /// The lexicon's least arc weight, which lets the search skip lexicon
    /// probes no arc could pass, from the speller's second search on.
    ///
    /// Finding it reads the lexicon's whole transition table, a few
    /// milliseconds for a large lexicon, which a speller loaded to check one
    /// word would pay for nothing; over many words it pays for itself many
    /// times. The search gives the same results with or without it.
    pub(crate) fn lexicon_least_arc_weight(&self) -> Option<Weight> {
        if self
            .searched
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            self.lexicon.least_arc_weight()
        } else {
            None
        }
    }

    /// Borrow a search's tables, emptied, from an earlier search where one is
    /// going spare.
    pub(crate) fn take_search_scratch(&self, flag_width: usize) -> worker::SearchScratch {
        let taken = self.scratch_pool.lock().pop();
        match taken {
            Some(mut scratch) => {
                scratch.reset(flag_width);
                scratch
            }
            None => worker::SearchScratch::new(flag_width, self.texts.clone()),
        }
    }

    /// Hand a search's tables back, unless a large search has left them
    /// holding more memory than is worth keeping between words.
    pub(crate) fn give_search_scratch(&self, scratch: worker::SearchScratch) {
        if scratch.capacity() <= SCRATCH_POOL_LIMIT {
            self.scratch_pool.lock().push(scratch);
        }
    }

    /// Hand a determinisation back for the next search to reuse.
    pub(crate) fn give_subsets(&self, subsets: subset::MutatorSubsets) {
        if subsets.len() <= SUBSET_POOL_LIMIT {
            self.subset_pool.lock().push(subsets);
        }
    }

    fn _suggest_with_config(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
        mode: OutputMode,
    ) -> Vec<Suggestion> {
        if word.len() == 0 {
            return vec![];
        }

        // Compared and merged composed, whichever form the word was typed in
        // and the lexicon has.
        let typed = word;
        let word = &*nfc(typed);
        let case = word_variants(word);
        let mutation = case.mutation;

        // Case handling is not conditional on reweighting: without it, an
        // all-caps input used to produce no suggestions at all.
        let mut out = self
            .clone()
            .suggest_case(case, config, config.reweight.as_ref(), mode);

        // A lower-cased proper noun is still misspelled, but its lexicon form
        // in the right case is a useful correction. Keep this suggestion-only:
        // analyses must preserve tags, and correctness must not start
        // accepting the lower-cased form. Lower-case input only: the lexicons
        // take any run of capitals as an abbreviation, so for a capitalised
        // input this offers SUNN-áhkon for Sunn-áhkon.
        if config.recase && mode == OutputMode::WithoutTags && is_all_lower(word) {
            let candidates = self.clone().case_suggestions(word, config);
            if !candidates.is_empty() {
                merge_extra_suggestions(&mut out, candidates, config, &folded(word));
            }
        }

        // A separator can be absent from the error-model alphabet altogether,
        // and compound suppression weights can keep an otherwise exact
        // lexicon path outside the normal search. Probe only when the caller
        // assigns this correction class a weight.
        if let Some(boundary_weight) = config.boundary_edit_weight
            && mode == OutputMode::WithoutTags
        {
            let candidates = self
                .clone()
                .boundary_suggestions(word, boundary_weight, config);
            if !candidates.is_empty() {
                merge_extra_suggestions(&mut out, candidates, config, &folded(word));
            }
        }

        // Corrections only: an analysis describes one word, and a split is two.
        if let Some(split_weight) = config.word_split_weight
            && mode == OutputMode::WithoutTags
        {
            let splits = self.word_split_suggestions(word, mutation, split_weight, config);
            if !splits.is_empty() {
                merge_extra_suggestions(&mut out, splits, config, &folded(word));
            }
        }

        if mode == OutputMode::WithoutTags && word != typed {
            for suggestion in &mut out {
                suggestion.value = as_typed(&suggestion.value, typed);
            }
        }

        out
    }

    /// Lexicon forms that spell a lower-case input with some letters in upper
    /// case: title case and all caps, but also `iPod` or `IKT-vædtsaga`.
    ///
    /// These candidates bypass the error model because a model is not required
    /// to contain Unicode case arcs. The normal positional reweighting prices
    /// the case change, so they remain comparable with searched suggestions.
    fn case_suggestions(self: Arc<Self>, word: &str, config: &SpellerConfig) -> Vec<Suggestion> {
        let input_lower_str = folded(word);
        let input_lower: Vec<&str> = Graphemes::new(&input_lower_str).collect();
        let input_first = Graphemes::new(word).next();
        let mut dl_buf = Vec::new();
        let case_weight = direct_case_weight(config);

        self.clone()
            .caseless_lexicon_forms(word, config)
            .into_iter()
            .filter(|(value, _)| value.as_str() != word)
            .map(|(value, lexicon_weight)| {
                // One charge per part whose case changes: OSLO is one edit
                // from oslo, GÁ-LBBE-NAHK-båvsåjt three.
                let case_weight = Weight(case_weight.0 * case_changed_parts(&value, word) as f32);
                let penalties = compute_reweight_penalties(
                    &input_lower,
                    input_first,
                    &value,
                    Some(case_weight),
                    config.reweight.as_ref(),
                    &mut dl_buf,
                );
                let completed = config
                    .completion_marker
                    .as_ref()
                    .map(|marker| !value.ends_with(marker.as_str()));
                let total_weight = lexicon_weight + case_weight + penalties.additional_weight;

                let suggestion = match config.verbose {
                    true => Suggestion::new_with_details(
                        value,
                        total_weight,
                        completed,
                        WeightDetails {
                            lexicon_weight,
                            mutator_weight: case_weight,
                            reweight_start: penalties.start,
                            reweight_mid: penalties.mid,
                            reweight_end: penalties.end,
                        },
                    ),
                    false => Suggestion::new(value, total_weight, completed),
                };

                suggestion.with_lexicon_weight(lexicon_weight)
            })
            .collect()
    }

    /// Exact lexicon forms obtained by one separator edit.
    ///
    /// Like direct casing, this is suggestion-only and bypasses the error
    /// model. The configured raw charge and ordinary positional reweighting
    /// keep the result comparable with searched candidates.
    fn boundary_suggestions(
        self: Arc<Self>,
        word: &str,
        boundary_weight: Weight,
        config: &SpellerConfig,
    ) -> Vec<Suggestion> {
        let mutation = word_variants(word).mutation;
        let input_lower_str = folded(word);
        let input_lower: Vec<&str> = Graphemes::new(&input_lower_str).collect();
        let input_first = Graphemes::new(word).next();
        let mut dl_buf = Vec::new();

        boundary_variants(word)
            .into_iter()
            .filter_map(|typed_value| {
                // Prefer the spelling exactly as probed. Abbreviation
                // inflections such as `NSR:a` intentionally mix upper- and
                // lower-case; choosing a cheaper lower-case lexicon variant
                // first and then applying AllCaps would turn it into `NSR:A`.
                let (value, lexicon_weight, edit_weight) =
                    match self.clone().exact_lexicon_weight(&typed_value, config) {
                        Some(weight) => (typed_value, weight, boundary_weight),
                        None => {
                            // The lexicon's own casing of the probe
                            // (dna-prosessajda is DNA-prosessajda), changing as
                            // few letters as it can, then cheapest. Each part
                            // whose case the input's own casing does not
                            // explain is another edit, and costs one.
                            let plain =
                                recase_form(&typed_value.to_lowercase(), &typed_value, mutation);
                            let (value, weight) = self
                                .clone()
                                .caseless_lexicon_forms(&typed_value, config)
                                .into_iter()
                                // A never-suggest form must not win the choice
                                // and then be cut by the ceiling.
                                .filter(|(_, weight)| {
                                    config.max_weight.is_none_or(|max| *weight <= max)
                                })
                                .map(|(form, weight)| {
                                    (recase_form(&form, &typed_value, mutation), weight)
                                })
                                .min_by(|a, b| {
                                    case_changes(&a.0, &plain)
                                        .cmp(&case_changes(&b.0, &plain))
                                        .then(a.1.cmp(&b.1))
                                        .then_with(|| a.0.cmp(&b.0))
                                })?;
                            let edit_weight = boundary_weight
                                + Weight(
                                    direct_case_weight(config).0
                                        * case_changed_parts(&value, &plain) as f32,
                                );
                            (value, weight, edit_weight)
                        }
                    };
                let penalties = compute_reweight_penalties(
                    &input_lower,
                    input_first,
                    &value,
                    Some(edit_weight),
                    config.reweight.as_ref(),
                    &mut dl_buf,
                );
                let completed = config
                    .completion_marker
                    .as_ref()
                    .map(|marker| !value.ends_with(marker.as_str()));
                let total_weight = lexicon_weight + edit_weight + penalties.additional_weight;

                let suggestion = match config.verbose {
                    true => Suggestion::new_with_details(
                        value,
                        total_weight,
                        completed,
                        WeightDetails {
                            lexicon_weight,
                            mutator_weight: edit_weight,
                            reweight_start: penalties.start,
                            reweight_mid: penalties.mid,
                            reweight_end: penalties.end,
                        },
                    ),
                    false => Suggestion::new(value, total_weight, completed),
                }
                .with_lexicon_weight(lexicon_weight);

                Some(if suggestion.value().contains(' ') && !word.contains(' ') {
                    suggestion.with_word_split()
                } else {
                    suggestion
                })
            })
            .collect()
    }

    /// Corrections that put a space back where two words were run together.
    ///
    /// A boundary is offered when the lexicon accepts both halves as words in
    /// their own right — a pair of lexicon walks per boundary, no correction
    /// search. The weight is `split_weight` plus the halves' lexicon weights,
    /// and that sum is also the split's lexicon share.
    ///
    /// Every suggestion made here is marked a split, which is what keeps it
    /// from winning a tie against a whole word: see [`Suggestion::cmp`]. This
    /// is the only place the mark is applied, so a spaced suggestion the
    /// search itself found — the lexicon can spell a phrase — is not demoted.
    fn word_split_suggestions(
        self: Arc<Self>,
        word: &str,
        mutation: CaseMutation,
        split_weight: Weight,
        config: &SpellerConfig,
    ) -> Vec<Suggestion> {
        split_points(word)
            .filter_map(|(left, right)| {
                let (left_form, left_weight) =
                    self.clone().accepted_lexicon_weight(left, config)?;
                let (right_form, right_weight) =
                    self.clone().accepted_lexicon_weight(right, config)?;

                let value = SmolStr::from(format!(
                    "{} {}",
                    recase_split_half(left_form, left, mutation),
                    recase_split_half(right_form, right, mutation)
                ));
                let lexicon_weight = left_weight + right_weight;
                let completed = config
                    .completion_marker
                    .as_ref()
                    .map(|marker| !value.ends_with(marker.as_str()));

                let suggestion = match config.verbose {
                    true => Suggestion::new_with_details(
                        value,
                        split_weight + lexicon_weight,
                        completed,
                        WeightDetails {
                            lexicon_weight,
                            // No mutator path was walked to reach a split, so
                            // the charge for the space stands in for one.
                            mutator_weight: split_weight,
                            reweight_start: 0.0,
                            reweight_mid: 0.0,
                            reweight_end: 0.0,
                        },
                    ),
                    false => Suggestion::new(value, split_weight + lexicon_weight, completed),
                };

                Some(
                    suggestion
                        .with_lexicon_weight(lexicon_weight)
                        .with_word_split(),
                )
            })
            .collect()
    }

    /// The lexicon's cheapest reading of `word`, and the form it read.
    ///
    /// The forms tried are the ones [`Speller::is_correct_with_config`] would
    /// try — the word as typed, then its case variants — so a half is a word
    /// here exactly when it is a word there. Cheapest rather than
    /// first-accepted, so that a word typed with caps lock on is not ranked
    /// worse than the same word typed plainly; ties keep the typed form.
    fn accepted_lexicon_weight(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
    ) -> Option<(SmolStr, Weight)> {
        let variants = match config.recase {
            true => word_variants(word).words,
            false => vec![],
        };

        std::iter::once(SmolStr::from(word))
            // `word_variants` echoes a lower-case input back at itself.
            .chain(variants.into_iter().filter(|w| w.as_str() != word))
            .filter_map(|variant| {
                let worker = SpellerWorker::new(
                    self.clone(),
                    self.read(&variant),
                    config,
                    OutputMode::WithoutTags,
                );

                worker.accepting_weight().map(|weight| (variant, weight))
            })
            .min_by_key(|(_, weight)| *weight)
    }

    /// Every lexicon form that spells `word` with any of its letters in the
    /// other case, in the lexicon's own case, with the cheapest weight of each.
    fn caseless_lexicon_forms(
        self: Arc<Self>,
        word: &str,
        config: &SpellerConfig,
    ) -> Vec<(SmolStr, Weight)> {
        SpellerWorker::new(
            self.clone(),
            self.read(word),
            config,
            OutputMode::WithoutTags,
        )
        .caseless_forms()
    }

    /// The cheapest lexicon-only path accepting `word` exactly as written.
    fn exact_lexicon_weight(self: Arc<Self>, word: &str, config: &SpellerConfig) -> Option<Weight> {
        let worker = SpellerWorker::new(
            self.clone(),
            self.read(word),
            config,
            OutputMode::WithoutTags,
        );

        worker.accepting_weight()
    }

    /// get the error model automaton
    pub fn mutator(&self) -> &T {
        &self.mutator
    }

    /// get the language model automaton
    pub fn lexicon(&self) -> &U {
        &self.lexicon
    }

    fn alphabet_translator(&self) -> &Vec<SymbolNumber> {
        &self.alphabet_translator
    }

    /// The flag diacritic operation of lexicon symbol `symbol`, if it is one.
    #[inline(always)]
    fn flag_operation(&self, symbol: SymbolNumber) -> Option<&FlagDiacriticOperation> {
        self.flag_operations.get(symbol.0 as usize)?.as_ref()
    }

    /// The upper-case counterpart of lexicon symbol `symbol`, if it is a
    /// lower-case letter and the lexicon has one.
    #[inline(always)]
    fn upper_of(&self, symbol: SymbolNumber) -> Option<SymbolNumber> {
        *self.upper_of.get(symbol.0 as usize)?
    }

    /// The lower-case counterpart of lexicon symbol `symbol`, if it is an
    /// upper-case letter and the lexicon has one.
    #[inline(always)]
    fn lower_of(&self, symbol: SymbolNumber) -> Option<SymbolNumber> {
        *self.lower_of.get(symbol.0 as usize)?
    }

    /// The symbols an `@_UNKNOWN_@` on the mutator's output tape stands for.
    fn unknown_output_domain(&self) -> &[SymbolNumber] {
        &self.unknown_output_domain
    }

    /// The error model's symbol for lexicon symbol `symbol`: its unknown one
    /// where it has none.
    #[inline(always)]
    fn mutator_of(&self, symbol: SymbolNumber) -> SymbolNumber {
        self.mutator_of[symbol.0 as usize]
    }

    /// Every way the lexicon spells `word`, whichever of Unicode's forms its
    /// letters are in. The lexicon says what the symbols are for the error
    /// model too, so that the search can walk both over one place in the word.
    ///
    /// A letter the lexicon does not have is the symbol it was given for the
    /// error model's, or else the lexicon's unknown one.
    fn read(&self, word: &str) -> Reading {
        tracing::trace!("reading: {}", word);
        let alphabet = self.lexicon().alphabet();
        alphabet.letters().read(word, |letter| {
            let known = self.mutator().alphabet().letters().symbol(letter);
            Some(match known {
                Some(symbol) => self.alphabet_translator[symbol.0 as usize],
                None => alphabet.unknown().unwrap_or(SymbolNumber::ZERO),
            })
        })
    }

    fn suggest_case(
        self: Arc<Self>,
        case: CaseHandler,
        config: &SpellerConfig,
        reweight: Option<&ReweightingConfig>,
        output_mode: OutputMode,
    ) -> Vec<Suggestion> {
        use crate::tokenizer::case_handling::*;

        tracing::trace!("suggesting cases...");
        let CaseHandler {
            original_input,
            mutation,
            mode,
            words,
        } = case;
        // Total weight and the lexicon's share of it, keyed by output form. The
        // two travel together so that when a later case variant improves a
        // form's weight, the lexicon share follows that winning path instead of
        // being left behind at whichever path got there first — the share is
        // the tie-break key in `Suggestion::cmp`, and a stale one would break
        // ties on evidence from a path that lost.
        let mut best: HashMap<SmolStr, (Weight, Weight)> = HashMap::new();
        let mut suggestion_data: Option<HashMap<SmolStr, SuggestionData>> = if config.verbose {
            Some(HashMap::new())
        } else {
            None
        };

        let input_lower_str = folded(&original_input);
        let input_lower: Vec<&str> = Graphemes::new(&input_lower_str).collect();
        let input_first: Option<&str> = Graphemes::new(original_input.as_str()).next();
        let mut dl_buf: Vec<usize> = Vec::new();
        let reweight_ctx = ReweightContext::new(&original_input, mutation, reweight);

        // `word_variants` echoes the input itself for lower-case words; searching
        // an identical variant twice can only reproduce the same suggestions.
        for word in
            std::iter::once(&original_input).chain(words.iter().filter(|w| **w != original_input))
        {
            tracing::trace!("suggesting for word {}", word);
            let worker = SpellerWorker::new(self.clone(), self.read(&word), config, output_mode)
                .with_reweight_ctx(reweight_ctx.clone());
            let suggestions = worker.suggest();

            match mode {
                CaseMode::MergeAll => {
                    tracing::trace!("Case merge all");
                    for mut sugg in suggestions.into_iter() {
                        tracing::trace!("for {}", sugg.value);

                        // Apply case mutation first (for output display),
                        // then calculate penalties using case-insensitive comparison below
                        sugg.value = recase_form(sugg.value(), &original_input, mutation);

                        let ReweightPenalties {
                            start: penalty_start,
                            mid: penalty_middle,
                            end: penalty_end,
                            additional_weight,
                        } = compute_reweight_penalties(
                            &input_lower,
                            input_first,
                            sugg.value(),
                            sugg.weight_details.as_ref().map(|d| d.mutator_weight),
                            reweight,
                            &mut dl_buf,
                        );

                        tracing::trace!(
                            "Penalty: +{} = {} + {} + {}",
                            additional_weight,
                            penalty_start,
                            penalty_middle,
                            penalty_end
                        );

                        let weight = sugg.weight + additional_weight;
                        let lexicon_weight = sugg.lexicon_weight;

                        best.entry(sugg.value.clone())
                            .and_modify(|entry| {
                                tracing::trace!(
                                    "=> Reweighting: {} {} = {} + {}",
                                    sugg.value,
                                    weight,
                                    sugg.weight,
                                    additional_weight
                                );
                                if entry.0 > weight {
                                    *entry = (weight, lexicon_weight);
                                    // Update suggestion data (only when verbose)
                                    if let Some(ref mut data) = suggestion_data {
                                        let (lex_w, mut_w) =
                                            if let Some(ref details) = sugg.weight_details {
                                                (details.lexicon_weight, details.mutator_weight)
                                            } else {
                                                (Weight(0.0), Weight(0.0))
                                            };
                                        data.insert(
                                            sugg.value.clone(),
                                            SuggestionData {
                                                lexicon_weight: lex_w,
                                                mutator_weight: mut_w,
                                                reweight_start: penalty_start,
                                                reweight_mid: penalty_middle,
                                                reweight_end: penalty_end,
                                            },
                                        );
                                    }
                                }
                            })
                            .or_insert_with(|| {
                                // Store suggestion data (only when verbose)
                                if let Some(ref mut data) = suggestion_data {
                                    let (lex_w, mut_w) =
                                        if let Some(ref details) = sugg.weight_details {
                                            (details.lexicon_weight, details.mutator_weight)
                                        } else {
                                            (Weight(0.0), Weight(0.0))
                                        };
                                    data.insert(
                                        sugg.value.clone(),
                                        SuggestionData {
                                            lexicon_weight: lex_w,
                                            mutator_weight: mut_w,
                                            reweight_start: penalty_start,
                                            reweight_mid: penalty_middle,
                                            reweight_end: penalty_end,
                                        },
                                    );
                                }
                                (weight, lexicon_weight)
                            });
                    }
                }
                CaseMode::FirstResults => {
                    if !suggestions.is_empty() {
                        let mut suggestions = suggestions;
                        apply_first_results_reweight(
                            &mut suggestions,
                            &original_input,
                            mutation,
                            &input_lower,
                            input_first,
                            reweight,
                            &mut dl_buf,
                        );
                        suggestions.sort();
                        if let Some(n_best) = config.n_best {
                            suggestions.truncate(n_best);
                        }
                        apply_weight_limits(&mut suggestions, config, &input_lower_str);
                        return suggestions;
                    }
                }
            }
        }

        // Fallback for mixed case: if FirstResults found nothing, try lowercase
        if mode == CaseMode::FirstResults {
            let lower = lower_case(&original_input);
            if lower.as_str() != original_input.as_str() {
                let worker =
                    SpellerWorker::new(self.clone(), self.read(&lower), config, output_mode)
                        .with_reweight_ctx(reweight_ctx.clone());
                let mut suggestions = worker.suggest();
                if !suggestions.is_empty() {
                    apply_first_results_reweight(
                        &mut suggestions,
                        &original_input,
                        mutation,
                        &input_lower,
                        input_first,
                        reweight,
                        &mut dl_buf,
                    );
                    suggestions.sort();
                    if let Some(n_best) = config.n_best {
                        suggestions.truncate(n_best);
                    }
                    apply_weight_limits(&mut suggestions, config, &input_lower_str);
                    return suggestions;
                }
            }
        }

        if best.is_empty() {
            return vec![];
        }
        let mut out: Vec<Suggestion>;
        if config.verbose {
            // Verbose mode: include weight details
            if let Some(s) = &config.completion_marker {
                out = best
                    .into_iter()
                    .map(|(k, (weight, lexicon_weight))| {
                        let data = suggestion_data.as_ref().and_then(|map| map.get(&k));
                        Suggestion {
                            value: k.clone(),
                            weight,
                            completed: Some(!k.ends_with(s)),
                            weight_details: data.map(|d| suggestion::WeightDetails {
                                lexicon_weight: d.lexicon_weight,
                                mutator_weight: d.mutator_weight,
                                reweight_start: d.reweight_start,
                                reweight_mid: d.reweight_mid,
                                reweight_end: d.reweight_end,
                            }),
                            lexicon_weight,
                            is_split: false,
                        }
                    })
                    .collect::<Vec<_>>();
            } else {
                out = best
                    .into_iter()
                    .map(|(k, (weight, lexicon_weight))| {
                        let data = suggestion_data.as_ref().and_then(|map| map.get(&k));
                        Suggestion {
                            value: k,
                            weight,
                            completed: None,
                            weight_details: data.map(|d| suggestion::WeightDetails {
                                lexicon_weight: d.lexicon_weight,
                                mutator_weight: d.mutator_weight,
                                reweight_start: d.reweight_start,
                                reweight_mid: d.reweight_mid,
                                reweight_end: d.reweight_end,
                            }),
                            lexicon_weight,
                            is_split: false,
                        }
                    })
                    .collect::<Vec<_>>();
            }
        } else {
            // Normal mode: no weight details
            if let Some(s) = &config.completion_marker {
                out = best
                    .into_iter()
                    .map(|(k, (weight, lexicon_weight))| Suggestion {
                        value: k.clone(),
                        weight,
                        completed: Some(!k.ends_with(s)),
                        weight_details: None,
                        lexicon_weight,
                        is_split: false,
                    })
                    .collect::<Vec<_>>();
            } else {
                out = best
                    .into_iter()
                    .map(|(k, (weight, lexicon_weight))| Suggestion {
                        value: k,
                        weight,
                        completed: None,
                        weight_details: None,
                        lexicon_weight,
                        is_split: false,
                    })
                    .collect::<Vec<_>>();
            }
        }
        out.sort();
        if let Some(n_best) = config.n_best {
            out.truncate(n_best);
        }
        apply_weight_limits(&mut out, config, &input_lower_str);

        out
    }
}

#[cfg(test)]
mod reweight_tests {
    use super::*;

    fn graphemes(s: &str) -> Vec<&str> {
        Graphemes::new(s).collect()
    }

    // #65: a correction that only differs from the input by the case of the
    // first letter must carry the start penalty, not 0/0/0.
    #[test]
    fn first_letter_case_change_gets_start_penalty() {
        let reweight = ReweightingConfig::default_const();
        let input_lower = graphemes("girona");
        let mut dl = Vec::new();

        let p = compute_reweight_penalties(
            &input_lower,
            Some("g"),
            "Girona",
            None,
            Some(&reweight),
            &mut dl,
        );
        assert_eq!(p.start, reweight.start_penalty);
        assert_eq!(p.mid, 0.0);
        assert_eq!(p.end, 0.0);
        assert_eq!(p.additional_weight, Weight(reweight.start_penalty));
    }

    // An error model that charged next to nothing for what the strings call a
    // long substitution is describing one authored correction, not many typos:
    // there is no edit position to adjust for. This is what keeps
    // `words.default.txt` entries — and the `nuvviDspeller` version strings
    // built in the same format — at the weight their author gave them.
    #[test]
    fn authored_correction_is_not_reweighted() {
        let reweight = ReweightingConfig::default_const();
        let input_lower = graphemes("nuvvidspeller");
        let mut dl = Vec::new();

        let p = compute_reweight_penalties(
            &input_lower,
            Some("n"),
            "Divvun speller for Northern Sami",
            Some(Weight(1.0)),
            Some(&reweight),
            &mut dl,
        );

        assert_eq!(p.additional_weight, Weight(0.0));
        assert_eq!((p.start, p.mid, p.end), (0.0, 0.0, 0.0));
    }

    // An ordinary typo, which any error model charges a real edit for, keeps
    // its positional penalty.
    #[test]
    fn ordinary_edit_is_still_reweighted() {
        let reweight = ReweightingConfig::default_const();
        let input_lower = graphemes("kat");
        let mut dl = Vec::new();

        let p = compute_reweight_penalties(
            &input_lower,
            Some("k"),
            "cat",
            Some(Weight(10.0)),
            Some(&reweight),
            &mut dl,
        );

        assert_eq!(p.start, reweight.start_penalty);
        assert_eq!(p.additional_weight, Weight(reweight.start_penalty));
    }

    // Without a configured `ReweightingConfig` there are no penalties — but the
    // caller still gets a well-formed result, because case handling runs either
    // way.
    #[test]
    fn no_reweight_config_means_no_penalties() {
        let input_lower = graphemes("kat");
        let mut dl = Vec::new();

        let p = compute_reweight_penalties(&input_lower, Some("k"), "cat", None, None, &mut dl);

        assert_eq!(p.additional_weight, Weight(0.0));
    }

    // The curve is an interpolation *between the configured penalties*, so its
    // endpoints have to be those penalties exactly — otherwise turning it on
    // would silently retune the two anchors an operator did configure.
    #[test]
    fn curve_endpoints_are_the_configured_penalties() {
        let reweight = ReweightingConfig {
            start_penalty: 10.0,
            end_penalty: 7.0,
            mid_penalty: 5.0,
            curve: Some(5.0),
        };

        assert_eq!(reweight.penalty_at(0.0), 10.0);
        assert_eq!(reweight.penalty_at(1.0), 7.0);
    }

    // Without a curve every interior position costs the same: the flat middle
    // zone. This is the property that makes the field safe to default to
    // `None` — an unconfigured speller prices exactly as it always did.
    #[test]
    fn no_curve_means_a_flat_middle() {
        let reweight = ReweightingConfig::default_const();
        assert!(reweight.curve.is_none());

        for i in 0..=10 {
            assert_eq!(reweight.penalty_at(i as f32 / 10.0), reweight.mid_penalty);
        }
    }

    // An exponent that cannot be read as a decay rate must not produce a
    // negative or NaN penalty; it means "no curve".
    #[test]
    fn nonsensical_curve_exponent_falls_back_to_flat() {
        for k in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let reweight = ReweightingConfig {
                curve: Some(k),
                ..ReweightingConfig::default_const()
            };
            assert_eq!(reweight.penalty_at(0.5), reweight.mid_penalty);
        }
    }

    // The point of the whole exercise: two corrections that the three-zone
    // model prices identically — one middle edit each, same word length — are
    // told apart once the middle is a curve, because one of them sits a single
    // character in from the start and the other sits halfway along.
    #[test]
    fn curve_prices_an_edit_by_how_far_into_the_word_it_fell() {
        let flat = ReweightingConfig::default_const();
        let curved = ReweightingConfig {
            curve: Some(5.0),
            ..ReweightingConfig::default_const()
        };
        let input_lower = graphemes("abcdefghij");
        let mut dl = Vec::new();

        let mut price = |sugg: &str, r: &ReweightingConfig| {
            compute_reweight_penalties(&input_lower, Some("a"), sugg, None, Some(r), &mut dl).mid
        };

        // Three zones: both are "one middle edit", so both cost the same.
        assert_eq!(price("axcdefghij", &flat), price("abcdexghij", &flat));

        // With a curve the near-start edit costs strictly more, and both still
        // cost at least the middle penalty they would have cost before.
        let ns = price("axcdefghij", &curved);
        let ce = price("abcdexghij", &curved);
        assert!(ns > ce, "near-start {ns} should exceed central {ce}");
        assert!(ce >= flat.mid_penalty, "central {ce} fell below the floor");
        assert!(
            ns < curved.start_penalty,
            "near-start {ns} should stay under the start anchor"
        );
    }

    // The authored-correction bypass keys on `mid_penalty` — the configured
    // number, not whatever the curve charges at some position. A curve must
    // not move that threshold, or entries in `words.default.txt` would start
    // being reweighted depending on where in the word they differ.
    #[test]
    fn curve_does_not_move_the_authored_correction_threshold() {
        let curved = ReweightingConfig {
            curve: Some(5.0),
            ..ReweightingConfig::default_const()
        };
        let input_lower = graphemes("nuvvidspeller");
        let mut dl = Vec::new();

        let p = compute_reweight_penalties(
            &input_lower,
            Some("n"),
            "Divvun speller for Northern Sami",
            Some(Weight(1.0)),
            Some(&curved),
            &mut dl,
        );

        assert_eq!(p.additional_weight, Weight(0.0));
        assert_eq!((p.start, p.mid, p.end), (0.0, 0.0, 0.0));
    }

    // No case difference at the first letter => no extra penalty.
    #[test]
    fn identical_first_letter_case_no_penalty() {
        let reweight = ReweightingConfig::default_const();
        let input_lower = graphemes("girona");
        let mut dl = Vec::new();

        let p = compute_reweight_penalties(
            &input_lower,
            Some("G"),
            "Girona",
            None,
            Some(&reweight),
            &mut dl,
        );
        assert_eq!(p.start, 0.0);
        assert_eq!(p.mid, 0.0);
        assert_eq!(p.end, 0.0);
        assert_eq!(p.additional_weight, Weight(0.0));
    }

    // A real first-letter substitution (different letters) is unaffected by the
    // case-only branch and still gets the start penalty exactly once.
    #[test]
    fn real_first_letter_edit_not_double_counted() {
        let reweight = ReweightingConfig::default_const();
        let input_lower = graphemes("kat");
        let mut dl = Vec::new();

        let p = compute_reweight_penalties(
            &input_lower,
            Some("k"),
            "cat",
            None,
            Some(&reweight),
            &mut dl,
        );
        assert_eq!(p.start, reweight.start_penalty);
        assert_eq!(p.end, 0.0);
        assert_eq!(p.additional_weight, Weight(reweight.start_penalty));
    }

    // #65: the case reweight penalty can push the correct recapitalisation past
    // the beam; case-only variants of the input must survive the beam filter.
    #[test]
    fn beam_filter_keeps_case_only_variant() {
        let mut out = vec![
            Suggestion::new(SmolStr::new("girnoa"), Weight(5.0), None), // best, non-variant
            Suggestion::new(SmolStr::new("Girona"), Weight(25.0), None), // case-only variant
            Suggestion::new(SmolStr::new("garona"), Weight(25.0), None), // non-variant
        ];
        out.sort();

        let config = SpellerConfig {
            beam: Some(Weight(0.5)),
            max_weight: None,
            ..SpellerConfig::default()
        };
        apply_weight_limits(&mut out, &config, "girona");

        assert!(
            out.iter().any(|s| s.value() == "Girona"),
            "case-only variant should survive the beam: {:?}",
            out.iter().map(|s| s.value()).collect::<Vec<_>>()
        );
        assert!(
            !out.iter().any(|s| s.value() == "garona"),
            "non-variant beyond the beam should be dropped"
        );
        assert!(out.iter().any(|s| s.value() == "girnoa"));
    }
}

#[cfg(test)]
mod boundary_variant_tests {
    use super::*;

    fn variants(word: &str) -> Vec<String> {
        boundary_variants(word)
            .into_iter()
            .map(String::from)
            .collect()
    }

    #[test]
    fn inserts_internal_and_final_boundaries_but_not_leading_ones() {
        let candidates = variants("NSRa");
        assert!(candidates.contains(&"NSR:a".to_string()));
        assert!(candidates.contains(&"NSR-a".to_string()));
        assert!(candidates.contains(&"NSR a".to_string()));
        assert!(candidates.contains(&"NSRa-".to_string()));
        assert!(!candidates.contains(&"-NSRa".to_string()));
    }

    #[test]
    fn deletes_and_replaces_existing_boundaries() {
        let candidates = variants("IKT-a");
        assert!(candidates.contains(&"IKTa".to_string()));
        assert!(candidates.contains(&"IKT:a".to_string()));
        assert!(candidates.contains(&"IKT a".to_string()));
    }

    #[test]
    fn deletes_a_contiguous_punctuation_run_as_one_edit() {
        let candidates = variants("luojt...");
        assert!(candidates.contains(&"luojt".to_string()));

        let candidates = variants("oarjjel,-");
        assert!(candidates.contains(&"oarjjel".to_string()));
    }

    #[test]
    fn never_cuts_through_a_grapheme_cluster() {
        let candidates = variants("ǫ́a");
        assert!(candidates.contains(&"ǫ́-a".to_string()));
        assert!(!candidates.iter().any(|candidate| candidate == "ǫ-́a"));
    }
}

#[cfg(test)]
mod word_split_tests {
    use super::*;

    fn points(word: &str) -> Vec<(String, String)> {
        split_points(word)
            .map(|(l, r)| (l.to_string(), r.to_string()))
            .collect()
    }

    // Every interior boundary, and no others.
    #[test]
    fn split_points_cover_the_interior_boundaries() {
        assert_eq!(
            points("carcat"),
            [
                ("ca".to_string(), "rcat".to_string()),
                ("car".to_string(), "cat".to_string()),
                ("carc".to_string(), "at".to_string()),
            ]
        );
    }

    // A one-grapheme half is never offered.
    #[test]
    fn split_points_refuse_a_one_grapheme_half() {
        assert_eq!(
            points("cats"),
            [("ca".to_string(), "ts".to_string())],
            "four graphemes leave exactly the middle boundary"
        );
        assert!(points("cat").is_empty());
        assert!(points("ca").is_empty());
        assert!(points("c").is_empty());
        assert!(points("").is_empty());
    }

    // A combining sequence is one grapheme and cannot be cut through.
    #[test]
    fn split_points_are_grapheme_boundaries() {
        // "ǫ́" is o-with-ogonek plus a combining acute: one grapheme, 4 bytes.
        let word = "ǫ́ǫ́ǫ́ǫ́";
        assert_eq!(word.len(), 16);
        for (left, right) in split_points(word) {
            assert!(
                word.starts_with(left) && word.ends_with(right),
                "halves must be slices of the input"
            );
            assert_eq!(left.len() % 4, 0, "cut through a grapheme: {:?}", left);
        }
        assert_eq!(split_points(word).count(), 1);
    }

    // The capital goes back on the half it was typed on, and only there.
    #[test]
    fn recasing_a_half_follows_the_typed_case() {
        assert_eq!(
            recase_split_half(SmolStr::new("olu"), "Olu", CaseMutation::FirstCaps),
            "Olu"
        );
        assert_eq!(
            recase_split_half(
                SmolStr::new("lávdegoddi"),
                "lávdegoddi",
                CaseMutation::FirstCaps
            ),
            "lávdegoddi"
        );
        assert_eq!(
            recase_split_half(SmolStr::new("olu"), "OLU", CaseMutation::AllCaps),
            "OLU"
        );
        assert_eq!(
            recase_split_half(SmolStr::new("olu"), "olu", CaseMutation::None),
            "olu"
        );
        // A capitalised half keeps its capital under CaseMutation::None.
        assert_eq!(
            recase_split_half(SmolStr::new("girji"), "Girji", CaseMutation::None),
            "Girji"
        );
    }

    fn sugg(value: &str, weight: f32) -> Suggestion {
        Suggestion::new(SmolStr::new(value), Weight(weight), None)
    }

    // The n-best cut is taken after the split is placed, not before.
    #[test]
    fn merged_splits_take_their_place_in_the_order() {
        let mut out = vec![sugg("carts", 5.0), sugg("cards", 30.0)];
        let config = SpellerConfig {
            n_best: Some(2),
            ..SpellerConfig::default()
        };

        merge_extra_suggestions(&mut out, vec![sugg("car ts", 20.0)], &config, "carts");

        assert_eq!(
            out.iter().map(Suggestion::value).collect::<Vec<_>>(),
            ["carts", "car ts"],
            "the split displaces the dearer correction"
        );
    }

    // Reached both ways, the cheaper account is kept.
    #[test]
    fn a_split_that_duplicates_a_correction_keeps_the_cheaper() {
        let config = SpellerConfig::default();

        let mut cheaper_split = vec![sugg("car ts", 30.0)];
        merge_extra_suggestions(
            &mut cheaper_split,
            vec![sugg("car ts", 20.0)],
            &config,
            "carts",
        );
        assert_eq!(cheaper_split.len(), 1);
        assert_eq!(cheaper_split[0].weight(), Weight(20.0));

        let mut dearer_split = vec![sugg("car ts", 10.0)];
        merge_extra_suggestions(
            &mut dearer_split,
            vec![sugg("car ts", 20.0)],
            &config,
            "carts",
        );
        assert_eq!(dearer_split.len(), 1);
        assert_eq!(dearer_split[0].weight(), Weight(10.0));
    }

    // A split is not exempt from `max_weight`.
    #[test]
    fn a_split_beyond_max_weight_is_dropped() {
        let mut out = vec![sugg("carts", 5.0)];
        let config = SpellerConfig {
            max_weight: Some(Weight(15.0)),
            ..SpellerConfig::default()
        };

        merge_extra_suggestions(&mut out, vec![sugg("car ts", 20.0)], &config, "carts");

        assert_eq!(
            out.iter().map(Suggestion::value).collect::<Vec<_>>(),
            ["carts"]
        );
    }

    // Off unless asked for, under the name the config file uses.
    #[test]
    fn word_split_weight_defaults_to_off() {
        assert_eq!(SpellerConfig::default().word_split_weight, None);

        let parsed: SpellerConfig = serde_json::from_str(r#"{"n-best": 10}"#)
            .expect("a config without the field is still a config");
        assert_eq!(parsed.word_split_weight, None);

        let parsed: SpellerConfig = serde_json::from_str(r#"{"word-split-weight": 35.0}"#)
            .expect("the field parses as a plain number");
        assert_eq!(parsed.word_split_weight, Some(Weight(35.0)));
    }

    // node-pool-size is gone with the node pool, but every config.json shipped
    // so far carries it, so a config naming it must still load.
    #[test]
    fn configs_with_the_retired_node_pool_size_still_load() {
        for json in [
            r#"{"n-best": 7, "node-pool-size": 128}"#,
            r#"{"n_best": 7, "node_pool_size": 128}"#,
        ] {
            let parsed: SpellerConfig =
                serde_json::from_str(json).expect("an old config still loads");
            assert_eq!(parsed.n_best, Some(7));
        }
    }
}

#[cfg(test)]
mod weight_limit_tests {
    use super::*;

    fn sugg(value: &str, weight: f32) -> Suggestion {
        Suggestion::new(value.into(), Weight(weight), None)
    }

    fn config(max_weight: Option<f32>, beam: Option<f32>) -> SpellerConfig {
        let mut c = SpellerConfig::default();
        c.max_weight = max_weight.map(Weight);
        c.beam = beam.map(Weight);
        c
    }

    /// A never-suggest form must not reach the user through the case-only
    /// exemption.
    ///
    /// GiellaLT marks a form never-suggest by pricing its tags in the
    /// thousands, against a max-weight ceiling that filters them out. The
    /// exemption used to override that ceiling, so any such form differing
    /// from the input by case alone came back: South Sámi offered
    /// `ennh` -> `ENNH` at 10025 against a ceiling of 10000, and because those
    /// forms sort last no recall measurement noticed.
    #[test]
    fn case_only_exemption_does_not_bypass_max_weight() {
        let mut out = vec![sugg("ennh", 30.0), sugg("ENNH", 10025.0)];
        apply_weight_limits(&mut out, &config(Some(10000.0), None), "ennh");
        assert_eq!(
            out.iter().map(|s| s.value()).collect::<Vec<_>>(),
            ["ennh"],
            "a case variant above max_weight must be dropped"
        );
    }

    /// ...but the exemption still has to do its job against the beam, which is
    /// relative to the best candidate and would otherwise prune a legitimate
    /// recapitalisation for being the only thing found (#65).
    #[test]
    fn case_only_exemption_still_survives_the_beam() {
        let mut out = vec![sugg("amerihkká", 10.0), sugg("Amerik", 400.0)];
        apply_weight_limits(&mut out, &config(Some(10000.0), Some(20.0)), "amerik");
        assert!(
            out.iter().any(|s| s.value() == "Amerik"),
            "a case variant under max_weight must survive the beam, got {:?}",
            out.iter().map(|s| s.value()).collect::<Vec<_>>()
        );
    }

    /// A non-case candidate gets no exemption from either limit.
    #[test]
    fn ordinary_candidates_obey_both_limits() {
        let mut out = vec![sugg("cat", 10.0), sugg("dog", 400.0), sugg("cow", 20000.0)];
        apply_weight_limits(&mut out, &config(Some(10000.0), Some(20.0)), "cat");
        assert_eq!(out.iter().map(|s| s.value()).collect::<Vec<_>>(), ["cat"]);
    }
}

#[cfg(test)]
mod mark_tests {
    use super::*;
    use crate::transducer::dhfst::acceptor::DhfstAcceptor;
    use crate::transducer::dhfst::acceptor_writer::{AcceptorOptions, write_acceptor};
    use crate::transducer::hfst::HfstTransducer;
    use crate::transducer::hfst::test_support::{OlState, ol_bytes};
    use crate::util::normal::nfd;

    /// A lexicon of `words`, each the symbols it is spelled with.
    fn lexicon(symbols: &[&str], words: &[&[&str]]) -> HfstTransducer {
        let number = |symbol: &str| symbols.iter().position(|s| *s == symbol).unwrap() as u16;
        let mut states: Vec<OlState> = vec![(None, vec![])];
        for word in words {
            let mut state = 0;
            for symbol in *word {
                let (next, symbol) = (states.len() as u32, number(symbol));
                states[state].1.push((symbol, symbol, next, 0.0));
                states.push((None, vec![]));
                state = next as usize;
            }
            states[state].0 = Some(0.0);
        }
        HfstTransducer::from_bytes(&ol_bytes(symbols, &states), "lexicon.hfst").expect("loads")
    }

    /// An error model that takes away or puts in one symbol.
    fn error_model(symbols: &[&str]) -> HfstTransducer {
        let letters = 1..symbols.len() as u16;
        let same = |state| letters.clone().map(move |x| (x, x, state, 0.0));
        let edits = (letters.clone()).flat_map(|x| [(x, 0, 1, 5.0), (0, x, 1, 5.0)]);
        let states = [
            (Some(0.0), same(0).chain(edits).collect()),
            (Some(0.0), same(1).collect()),
        ];
        HfstTransducer::from_bytes(&ol_bytes(symbols, &states), "errmodel.hfst").expect("loads")
    }

    /// Lushootseed's `x̌` is a letter and a mark in its lexicon, `é` in this
    /// one a single symbol, though both are one grapheme cluster.
    fn speller(errmodel_symbols: &[&str]) -> Arc<HfstSpeller<HfstTransducer, HfstTransducer>> {
        let symbols = ["@_EPSILON_SYMBOL_@", "x", "\u{30c}", "u", "e\u{301}"];
        let words: [&[&str]; 2] = [&["x", "\u{30c}", "u"], &["e\u{301}", "u"]];
        HfstSpeller::new(error_model(errmodel_symbols), lexicon(&symbols, &words))
    }

    const EDITED: [&str; 5] = ["@_EPSILON_SYMBOL_@", "x", "\u{30c}", "u", "e\u{301}"];

    fn accepts(speller: &Arc<HfstSpeller<HfstTransducer, HfstTransducer>>, word: &str) -> bool {
        speller.clone().is_correct(word)
    }

    #[test]
    fn a_mark_of_its_own_in_the_lexicon_is_read_from_the_word() {
        let speller = speller(&EDITED);
        for word in ["x\u{30c}u", "X\u{30c}u", "X\u{30c}U", "e\u{301}u"] {
            assert!(accepts(&speller, word), "{word}");
        }
        // Without the mark, with another one, and with one more.
        for word in ["xu", "x\u{301}u", "x\u{30c}\u{301}u", "eu"] {
            assert!(!accepts(&speller, word), "{word}");
        }
    }

    /// Yup'ik's `ng` is one symbol, and so is hfst's Hindi `स्ते`, two clusters
    /// by the older rules of Unicode that this reads by.
    #[test]
    fn a_symbol_of_several_letters_is_read_whole() {
        let symbols = ["@_EPSILON_SYMBOL_@", "a", "n", "g", "ng", "स्ते"];
        let words: [&[&str]; 4] = [&["a", "ng"], &["n", "a"], &["g", "a"], &["स्ते"]];
        let speller = HfstSpeller::new(error_model(&symbols), lexicon(&symbols, &words));
        for word in ["ang", "Ang", "ANG", "na", "ga", "स्ते"] {
            assert!(accepts(&speller, word), "{word}");
        }
        for word in ["an", "ag", "ng", "ng\u{303}a", "ang\u{303}"] {
            assert!(!accepts(&speller, word), "{word}");
        }
        for typed in ["angg", "aang", "ng"] {
            let found = speller.clone().suggest(typed);
            assert_eq!(found[0].value, "ang", "{typed}: {found:?}");
        }
    }

    /// Evenki's alphabet has a symbol for `а̄` that no arc has, as its rules
    /// take every one apart. An optimized-lookup header leaves it out of the
    /// input symbols, and a DHFST file has no such count.
    #[test]
    fn a_symbol_on_no_arc_of_a_dhfst_lexicon_is_not_read() {
        let symbols = ["@_EPSILON_SYMBOL_@", "x", "\u{30c}", "u", "x\u{30c}"];
        let source = lexicon(&symbols, &[&["x", "\u{30c}", "u"]]);
        let options = AcceptorOptions {
            threads: 1,
            ..AcceptorOptions::default()
        };
        let bytes = write_acceptor(&source, &symbols.map(String::from), &options)
            .expect("it writes")
            .bytes;
        let lexicon = DhfstAcceptor::from_bytes(&bytes, "acceptor.dhfst").expect("loads");
        let speller = HfstSpeller::new(error_model(&symbols), lexicon);
        assert!(speller.clone().is_correct("x\u{30c}u"));
        assert!(!speller.is_correct("xu"));
    }

    #[test]
    fn a_word_with_marks_of_their_own_gets_suggestions() {
        let speller = speller(&EDITED);
        for typed in ["xu", "x\u{30c}uu", "x\u{30c}\u{30c}u", "x\u{30c}"] {
            let found = speller.clone().suggest(typed);
            assert_eq!(found[0].value, "x\u{30c}u", "{typed}: {found:?}");
        }
    }

    const EPSILON: &str = "@_EPSILON_SYMBOL_@";

    /// Letters spelled as real lexicons spell them. Evenki's has `й` as one
    /// character beside `и` and a macron, Lushootseed's `š` beside `x` and the
    /// same caron, Votic's a mark below after `õ`, which is not its canonical
    /// place, Kiowa's one symbol for `ē̲` with its marks the other way round,
    /// and Sakirabiá's has `õ` in both forms.
    const MIXED: [&str; 17] = [
        EPSILON,
        "и",
        "\u{304}",
        "й",
        "\u{161}",
        "x",
        "\u{30c}",
        "\u{f5}",
        "\u{32d}",
        "\u{113}\u{332}",
        "o\u{303}",
        "n",
        "g",
        "ng",
        "s",
        "a",
        "\u{1c6}",
    ];
    const MIXED_WORDS: [&[&str]; 9] = [
        &["n", "и", "\u{304}", "й"],
        &["\u{161}", "a", "x", "\u{30c}"],
        &["a", "\u{f5}", "\u{32d}", "n"],
        &["n", "\u{113}\u{332}", "s"],
        &["s", "\u{f5}", "n"],
        &["a", "o\u{303}", "x"],
        &["n", "o\u{303}", "a", "\u{f5}"],
        &["a", "ng", "a"],
        &["s", "n", "g", "a"],
    ];

    fn mixed() -> Arc<HfstSpeller<HfstTransducer, HfstTransducer>> {
        HfstSpeller::new(error_model(&MIXED), lexicon(&MIXED, &MIXED_WORDS))
    }

    /// `word` as it is, and in each of Unicode's forms.
    fn forms(word: &str) -> [String; 3] {
        [word.into(), nfc(word).into(), nfd(word).into()]
    }

    #[test]
    fn a_word_is_accepted_in_every_form_of_its_letters() {
        let speller = mixed();
        for symbols in MIXED_WORDS {
            let word = symbols.concat();
            for typed in forms(&word) {
                assert!(
                    accepts(&speller, &typed),
                    "{typed} ({})",
                    typed.escape_unicode()
                );
                let capitals = typed.to_uppercase();
                assert!(accepts(&speller, &capitals), "{capitals}");
            }
        }
        // One form for one letter, and another for the next.
        assert!(accepts(&speller, "n\u{f5}ao\u{303}"));
    }

    #[test]
    fn a_word_that_is_not_one_is_refused_in_every_form_of_its_letters() {
        let speller = mixed();
        // Without a mark, with one more, with another one, and with a mark on
        // the letter beside.
        for word in [
            "nий",
            "nӣӣ",
            "ӣй",
            "sax\u{30c}",
            "\u{161}ax",
            "\u{161}\u{30c}ax\u{30c}",
        ] {
            for typed in forms(word) {
                assert!(
                    !accepts(&speller, &typed),
                    "{typed} ({})",
                    typed.escape_unicode()
                );
            }
        }
        for word in [
            "a\u{f5}n",
            "ao\u{32d}n",
            "nēs",
            "ne\u{332}s",
            "sòn",
            "son",
            "\u{1c6}",
        ] {
            for typed in forms(word) {
                assert!(
                    !accepts(&speller, &typed),
                    "{typed} ({})",
                    typed.escape_unicode()
                );
            }
        }
    }

    #[test]
    fn a_suggestion_has_the_letters_as_they_were_typed() {
        let speller = mixed();
        let best = |typed: &str| speller.clone().suggest(typed)[0].value.to_string();
        // Composed, as our keyboards send it, though the lexicon has the macron
        // apart. Unicode has no character for `x̌`.
        assert_eq!(best("nӣ"), "nӣй");
        assert_eq!(best("nий"), "nӣй");
        assert_eq!(best("\u{161}aax\u{30c}"), "\u{161}ax\u{30c}");
        // What is typed apart comes back apart, and `й` does not with it.
        assert_eq!(best("nи\u{304}"), "nи\u{304}й");
        assert_eq!(best("s\u{30c}aax\u{30c}"), "s\u{30c}ax\u{30c}");
    }

    #[test]
    fn no_suggestion_looks_like_the_typed_word_and_differs_from_it() {
        let speller = mixed();
        for symbols in MIXED_WORDS {
            let word = symbols.concat();
            for typed in forms(&word) {
                let found = speller.clone().suggest(&typed);
                let alike: Vec<&str> = (found.iter().map(|s| s.value()))
                    .filter(|value| nfc(value) == nfc(&typed))
                    .collect();
                assert_eq!(alike, [typed.as_str()], "{found:?}");
            }
        }
    }

    #[test]
    fn a_misspelling_costs_the_same_in_every_form_of_its_letters() {
        let speller = mixed();
        for word in [
            "nӣйй",
            "\u{161}aax\u{30c}",
            "a\u{f5}\u{32d}nn",
            "s\u{f5}\u{f5}n",
            "a\u{f5}xx",
        ] {
            let answers = forms(word).map(|typed| {
                assert!(!accepts(&speller, &typed), "{typed}");
                (speller.clone().suggest(&typed).iter())
                    .map(|s| (nfc(s.value()).into_owned(), s.weight()))
                    .collect::<Vec<_>>()
            });
            assert!(!answers[0].is_empty(), "{word}");
            assert_eq!(answers[0], answers[1], "{word}");
            assert_eq!(answers[0], answers[2], "{word}");
        }
    }

    /// The error model knows a letter the lexicon does not, here as one
    /// character, and takes it for what it is in either form.
    #[test]
    fn a_letter_of_the_error_model_alone_is_corrected_in_every_form() {
        let symbols = [EPSILON, "n", "a", "\u{f1}"];
        let states = [(
            Some(0.0),
            vec![(1, 1, 0, 0.0), (2, 2, 0, 0.0), (3, 1, 0, 1.0)],
        )];
        let model = HfstTransducer::from_bytes(&ol_bytes(&symbols, &states), "errmodel.hfst");
        let speller = HfstSpeller::new(
            model.expect("loads"),
            lexicon(&symbols[..3], &[&["n", "a"]]),
        );
        for typed in ["\u{f1}a", "n\u{303}a"] {
            assert!(!accepts(&speller, typed));
            assert_eq!(speller.clone().suggest(typed)[0].value, "na", "{typed}");
        }
    }

    #[test]
    fn a_form_is_generated_from_a_lemma_in_every_form_of_its_letters() {
        let speller = mixed();
        for typed in forms("nӣй") {
            let made = speller.clone().generate(&typed);
            assert_eq!(made.len(), 1, "{typed}: {made:?}");
            assert_eq!(made[0].surface, "nи\u{304}й");
        }
        assert!(speller.generate("nий").is_empty());
    }

    /// A lexicon of every word that `symbols`, but for epsilon, spell, and of
    /// no word with `last` anywhere but at its end.
    fn any_word_of(symbols: &[&str], last: &str) -> HfstTransducer {
        let arcs = (1..symbols.len() as u16)
            .map(|x| (x, x, u32::from(symbols[x as usize] == last), 0.0))
            .collect();
        let states: [OlState; 2] = [(Some(0.0), arcs), (Some(0.0), vec![])];
        HfstTransducer::from_bytes(&ol_bytes(symbols, &states), "lexicon.hfst").expect("loads")
    }

    /// The marks are symbols alone, in twos, and on the letter, so there are
    /// more ways to spell a pile of them than anyone can count.
    #[test]
    fn a_letter_under_a_pile_of_marks_takes_no_time() {
        let symbols = [
            EPSILON,
            "o",
            "\u{f5}",
            "\u{303}",
            "\u{304}",
            "\u{32d}",
            "\u{303}\u{303}",
            "\u{303}\u{304}",
            "\u{32d}\u{303}",
            "z",
        ];
        for lexicon in [
            any_word_of(&symbols, "z"),
            lexicon(&symbols, &[&["o", "z"]]),
        ] {
            let speller = HfstSpeller::new(error_model(&symbols), lexicon);
            for marks in [100, 10_000] {
                for pile in ["\u{303}", "\u{303}\u{304}\u{32d}"] {
                    let word = format!("o{}zo", pile.repeat(marks));
                    assert!(!accepts(&speller, &word));
                    let _ = speller.clone().suggest(&word);
                }
            }
        }
    }

    /// Each letter has two spellings, and the lexicon takes any letter after
    /// any: a way through it for every choice of them, all of one word.
    #[test]
    fn a_long_word_of_letters_with_two_spellings_takes_no_time() {
        let symbols = [
            EPSILON, "o\u{303}", "\u{f5}", "o", "\u{303}", "n", "g", "ng", "z",
        ];
        let speller = HfstSpeller::new(error_model(&symbols), any_word_of(&symbols, "z"));
        for letter in ["\u{f5}", "ng"] {
            let word = letter.repeat(3000);
            assert!(accepts(&speller, &word));
            assert!(!accepts(&speller, &format!("{word}zn")));
            assert_eq!(speller.clone().analyze_input(&word).len(), 1);
            // The search tries an edit at every letter, so its time grows with
            // the square of a word's length in any lexicon like this.
            let word = letter.repeat(200);
            let found = speller.clone().suggest(&word);
            assert_eq!(found[0].value, word);
            let found = speller.clone().suggest(&format!("{word}zn"));
            let right = format!("{word}z");
            assert!(found.iter().any(|s| s.value == right), "{found:?}");
        }
    }

    /// The lexicon has as many ways to capitalise a word as there are choices
    /// of its letters.
    #[test]
    fn a_long_word_that_any_letter_can_be_a_capital_in_takes_no_time() {
        let symbols = [EPSILON, "a", "A", "z"];
        let speller = HfstSpeller::new(error_model(&symbols), any_word_of(&symbols, "z"));
        let word = "a".repeat(200);
        assert_eq!(speller.suggest(&word)[0].value, word);
    }

    #[test]
    fn the_lexicon_says_what_a_symbol_is_and_not_the_error_model() {
        let speller = speller(&["@_EPSILON_SYMBOL_@", "x\u{30c}", "u", "e\u{301}"]);
        assert!(accepts(&speller, "x\u{30c}u"));
        assert!(accepts(&speller, "e\u{301}u"));
    }
}
