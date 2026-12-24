//! How an alphabet's symbols spell a word.
//!
//! `ӣ` is one character, or `и` and a macron, and a user cannot see which of
//! the two a keyboard sent. Lexicons differ too. Most have one symbol for a
//! letter and its marks, in either form, and Evenki's has one for the macron.
//! Some do both: Sakirabiá's has two for `õ`, and Hiligaynon's spells `nga`
//! with `n` and `g`, and other words with `ng`. So nothing here picks a
//! spelling: a [`Reading`] holds every way the symbols spell a word, comparing
//! text as Unicode does, and a walk follows those the transducer has arcs for.

use hashbrown::HashMap;
use smol_str::SmolStr;
use unic_segment::Graphemes;

use crate::transducer::alphabet::TransducerAlphabet;
use crate::types::{InputIndex, SymbolNumber};
use crate::util::normal::nfd;

/// The most characters a grapheme cluster can have to be spelled with several
/// symbols. No letter has more than five, but text can pile any number of marks
/// on one, and each multiplies the ways to spell it.
const SPELLED: usize = 8;

/// How many characters of a grapheme cluster may be spelled in another order
/// than their canonical one, where Unicode says that it makes no difference.
const REORDERED: usize = 4;

/// A symbol that spells the next of a word, and the place after it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Step {
    pub symbol: SymbolNumber,
    pub next: InputIndex,
}

/// Every way an alphabet's symbols spell a word. Place 0 is its start; the
/// places up to the end are those between its grapheme clusters, and the ones
/// past it are inside a cluster that is spelled with several symbols.
#[derive(Debug)]
pub(crate) struct Reading {
    /// A step from each place before the end, if there is one: nothing need
    /// start at the `g` of `ng`. Most words have no others.
    first: Vec<Option<Step>>,
    /// The other steps, each after the place it is from, in their order.
    others: Vec<(InputIndex, Step)>,
}

impl Reading {
    #[inline(always)]
    pub(crate) fn is_end(&self, place: InputIndex) -> bool {
        place.0 as usize == self.first.len()
    }

    /// The steps from `place`: none from the end.
    #[inline(always)]
    pub(crate) fn steps(&self, place: InputIndex) -> impl Iterator<Item = Step> + '_ {
        let start = self.others.partition_point(|(from, _)| *from < place);
        let others = (self.others[start..].iter()).take_while(move |(from, _)| *from == place);
        (self.first.get(place.0 as usize).copied().flatten())
            .into_iter()
            .chain(others.map(|(_, step)| *step))
    }

    /// One symbol for each place, for messages about the word.
    pub(crate) fn symbols(&self) -> impl Iterator<Item = SymbolNumber> + '_ {
        self.first.iter().flatten().map(|step| step.symbol)
    }
}

/// An alphabet's input symbols by the text they stand for, decomposed, so that
/// text in any form finds them.
#[derive(Debug)]
pub(crate) struct Letters {
    /// By their whole text: two for one text where it is in both forms.
    whole: HashMap<SmolStr, Vec<SymbolNumber>>,
    /// The most grapheme clusters any symbol has.
    longest: usize,
    /// Those of one cluster or a part of one, by their first character.
    parts: HashMap<char, Vec<(SmolStr, SymbolNumber)>>,
}

impl Letters {
    pub(crate) fn new(alphabet: &TransducerAlphabet) -> Letters {
        let mut letters = Letters {
            whole: HashMap::new(),
            longest: 0,
            parts: HashMap::new(),
        };
        for (text, symbol) in alphabet.input_symbols() {
            let text = SmolStr::from(nfd(text));
            let clusters = Graphemes::new(&text).count();
            letters.longest = letters.longest.max(clusters);
            if clusters == 1
                && let Some(first) = text.chars().next()
            {
                (letters.parts.entry(first).or_default()).push((text.clone(), symbol));
            }
            letters.whole.entry(text).or_default().push(symbol);
        }
        letters
    }

    /// A symbol for `text`, which is decomposed.
    pub(crate) fn symbol(&self, text: &str) -> Option<SymbolNumber> {
        self.whole.get(text)?.first().copied()
    }

    /// Every way to spell `word`. A grapheme cluster that nothing here spells
    /// is one step on the symbol `other` gives for it, decomposed, if any.
    pub(crate) fn read(&self, word: &str, other: impl Fn(&str) -> Option<SymbolNumber>) -> Reading {
        let text = nfd(word);
        let clusters: Vec<&str> = Graphemes::new(&text).collect();
        let mut first = Vec::with_capacity(clusters.len());
        let mut others = Vec::new();
        // The next place inside a cluster.
        let mut inside = clusters.len() as u32;
        let mut start = 0;

        for (at, cluster) in clusters.iter().enumerate() {
            let here = InputIndex(at as u32);
            let mut add = |from: InputIndex, step: Step| {
                if from == here && first.len() == at {
                    first.push(Some(step));
                } else {
                    others.push((from, step));
                }
            };

            let mut end = start;
            for (more, cluster) in clusters[at..].iter().take(self.longest).enumerate() {
                end += cluster.len();
                let next = here.incr(more as u32 + 1);
                for &symbol in self.whole.get(&text[start..end]).into_iter().flatten() {
                    add(here, Step { symbol, next });
                }
            }

            if cluster.chars().nth(SPELLED).is_none()
                && cluster.chars().skip(1).any(|c| self.parts.contains_key(&c))
            {
                self.spell(cluster, &mut Vec::new(), &mut |symbols| {
                    let mut from = here;
                    for (i, &symbol) in symbols.iter().enumerate() {
                        let next = if i + 1 == symbols.len() {
                            here.incr(1)
                        } else {
                            inside += 1;
                            InputIndex(inside)
                        };
                        add(from, Step { symbol, next });
                        from = next;
                    }
                });
            }

            if first.len() == at {
                first.push(other(cluster).map(|symbol| Step {
                    symbol,
                    next: here.incr(1),
                }));
            }
            start += cluster.len();
        }

        others.sort_by_key(|(from, _)| *from);
        Reading { first, others }
    }

    /// Hand `found` each way to spell `rest`, what is left of a grapheme
    /// cluster after the symbols `spelled`, if it takes several symbols.
    fn spell(
        &self,
        rest: &str,
        spelled: &mut Vec<SymbolNumber>,
        found: &mut impl FnMut(&[SymbolNumber]),
    ) {
        if rest.is_empty() {
            if spelled.len() > 1 {
                found(spelled);
            }
            return;
        }
        let any_order = !spelled.is_empty() && rest.chars().count() <= REORDERED;
        for (at, next) in rest.char_indices() {
            if at > 0 && (!any_order || rest[..at].contains(next)) {
                continue;
            }
            for (part, symbol) in self.parts.get(&next).into_iter().flatten() {
                if let Some(rest) = without(rest, part) {
                    spelled.push(*symbol);
                    self.spell(&rest, spelled, found);
                    spelled.pop();
                }
            }
        }
    }
}

/// What `text` has beside `part`, if `part` followed by that is `text` to
/// Unicode. Both are decomposed.
fn without(text: &str, part: &str) -> Option<String> {
    let mut rest = text.to_string();
    for c in part.chars() {
        rest.remove(rest.find(c)?);
    }
    (nfd(&format!("{part}{rest}")) == text).then_some(rest)
}
