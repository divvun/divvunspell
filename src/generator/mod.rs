//! Forward generation: lemma → inflected surface forms.
//!
//! `Speller::generate(lemma)` walks every accepting path through the
//! lexicon whose **input tape** starts with the supplied lemma symbols
//! and yields the corresponding *output* tape (the surface form),
//! paired with the morphological tag input symbols trailing the lemma.
//!
//! # FST orientation assumed
//!
//! This module assumes a **generator FST** in the giellaLT/HFST sense:
//! input tape = lemma + multichar morphology tags, output tape =
//! surface form. (e.g. `generator-gt-norm.hfstol` from giellaLT.) The
//! compiled inverse of an analyser; analyser FSTs (input = surface,
//! output = lemma+tags, e.g. `analyser-gt-norm.hfstol`) are the wrong
//! shape for this module — `analyze_input` already inverts those.
//!
//! Calling `generate` against a *speller acceptor* (input == output,
//! e.g. `acceptor.default.thfst` inside a `.bhfst` bundle) silently
//! yields just the citation form. There's no morphology on the output
//! tape to walk against.
//!
//! # Limitations of v0
//!
//! - **Cycles** are bounded by [`GeneratorConfig::max_depth`],
//!   [`GeneratorConfig::max_weight`], and the hard-stop
//!   [`GeneratorConfig::max_iterations`] cap. The walker is naive
//!   DFS-with-pruning, not best-first; very deep budgets can run for
//!   a long time even with the iteration cap.
//! - **Identity / unknown** symbols are not substituted; raw symbol
//!   passes through to the surface form.

use hashbrown::HashSet;
use smol_str::SmolStr;

use crate::transducer::Transducer;
use crate::transducer::reading::Reading;
use crate::types::{
    FlagDiacriticOperation, FlagDiacriticOperator, InputIndex, SymbolNumber, TransitionTableIndex,
    ValueNumber, Weight,
};

/// One generated surface form for a lemma.
#[derive(Debug, Clone)]
pub struct GenerationResult {
    /// The inflected surface form (decoded from the FST's output tape).
    pub surface: SmolStr,
    /// The morphological analysis: the multichar tag symbols trailing
    /// the lemma on the FST's input tape, joined into a single string
    /// (e.g. `"+V+Inf"`, `"+V+Action+Acc+Sg"`).
    pub analysis: SmolStr,
    /// Cumulative weight of the path producing this form.
    pub weight: Weight,
}

/// Configuration for [`Speller::generate_with_config`](crate::speller::Speller::generate_with_config).
#[derive(Debug, Clone, Copy)]
pub struct GeneratorConfig {
    /// Maximum number of transitions to follow on a single path.
    pub max_depth: usize,
    /// Maximum cumulative path weight; paths exceeding this are pruned.
    pub max_weight: Weight,
    /// Maximum number of generation results to return; further paths
    /// are not emitted once this is reached. `None` = unbounded.
    pub max_results: Option<usize>,
    /// Hard cap on total recursive walk steps. Guarantees termination.
    /// `None` = unbounded.
    pub max_iterations: Option<u64>,
}

impl Default for GeneratorConfig {
    fn default() -> Self {
        Self {
            max_depth: 32,
            max_weight: Weight(40.0),
            max_results: Some(512),
            max_iterations: Some(200_000),
        }
    }
}

/// Run forward generation against `lexicon` (a generator FST) and
/// return every reachable surface form whose input-tape prefix
/// equals `lemma`.
pub(crate) fn generate_from_lexicon<T: Transducer>(
    lexicon: &T,
    lemma: &str,
    config: &GeneratorConfig,
) -> Vec<GenerationResult> {
    let lemma = lexicon.alphabet().letters().read(lemma, |_| None);

    let flag_size = lexicon.alphabet().state_size().0 as usize;
    let mut state = WalkState {
        lemma: &lemma,
        tags: Vec::with_capacity(32),
        output_acc: Vec::with_capacity(32),
        flag_state: vec![ValueNumber::ZERO; flag_size],
        results: Vec::new(),
        seen: HashSet::new(),
        on_path: HashSet::new(),
        iterations: 0,
        config: *config,
    };

    walk(
        lexicon,
        TransitionTableIndex(0),
        InputIndex(0),
        Weight::ZERO,
        0,
        &mut state,
    );
    state.results
}

fn walk<T: Transducer>(
    lexicon: &T,
    node_state: TransitionTableIndex,
    lemma_at: InputIndex,
    weight: Weight,
    depth: usize,
    ws: &mut WalkState<'_>,
) {
    ws.iterations += 1;
    if let Some(max) = ws.config.max_iterations {
        if ws.iterations > max {
            return;
        }
    }
    if depth > ws.config.max_depth {
        return;
    }
    if weight > ws.config.max_weight {
        return;
    }
    if let Some(max) = ws.config.max_results {
        if ws.results.len() >= max {
            return;
        }
    }

    // Emit if we're at a final state and the lemma is fully consumed
    // on the input tape. Multiple paths can yield identical
    // (surface, analysis) pairs; dedup at emit time.
    if ws.lemma.is_end(lemma_at) && lexicon.is_final(node_state) {
        let final_w = lexicon.final_weight(node_state).unwrap_or(Weight::ZERO);
        let total = weight + final_w;
        if total <= ws.config.max_weight {
            let alphabet = lexicon.alphabet();
            // surface = output tape; analysis = input tape *after* the
            // lemma chars (i.e. the morphology tag symbols).
            let surface = alphabet.string_from_symbols(&ws.output_acc);
            let analysis = alphabet.string_from_symbols(&ws.tags);
            let key = (surface.clone(), analysis.clone());
            if ws.seen.insert(key) {
                ws.results.push(GenerationResult {
                    surface,
                    analysis,
                    weight: total,
                });
            }
        }
    }

    // 1. Free input moves: epsilon-input arcs and flag diacritics.
    let operations = lexicon.alphabet().operations();
    for (input_sym, trans) in lexicon.free_arcs(node_state) {
        if input_sym == SymbolNumber::ZERO {
            try_advance(lexicon, trans, lemma_at, weight, depth, ws);
        } else if let Some(op) = operations.get(&input_sym) {
            try_advance_with_flag(lexicon, op, trans, lemma_at, weight, depth, ws);
        }
    }

    // 2. Symbol input moves.
    //
    //    Phase A: while we're still consuming lemma symbols, only
    //    follow the symbols that spell the next of the lemma on the
    //    input tape (input-side walk, like the speller). This is O(1)
    //    per step.
    //
    //    Phase B: once the lemma is consumed, enumerate all remaining
    //    input arcs — these are the morphology-tag arcs that carry
    //    multichar input symbols like `+V`, `+Sg`, etc.
    //
    //    `has_transitions(state.incr(), Some(sym))` MUST be checked
    //    before `transitions(state, sym)` — see same caveat in
    //    input-side callers in `speller/worker.rs`.
    let lemma = ws.lemma;
    if !lemma.is_end(lemma_at) {
        for step in lemma.steps(lemma_at) {
            let sym = step.symbol;
            if lexicon.has_transitions(node_state.incr(), Some(sym)) {
                for trans in lexicon.transitions(node_state, sym) {
                    try_advance(lexicon, trans, step.next, weight, depth, ws);
                }
            }
        }
    } else {
        let alpha_len = lexicon.alphabet().len();
        for sym_raw in 1u32..(alpha_len as u32) {
            let sym = SymbolNumber(sym_raw as u16);
            if !lexicon.has_transitions(node_state.incr(), Some(sym)) {
                continue;
            }
            // Any further real input must be a multichar tag: a single
            // character would mean we're walking through a longer lemma
            // that has the requested lemma as a prefix.
            let alphabet = lexicon.alphabet();
            let is_tag = !alphabet.is_flag(sym);
            if is_tag {
                if alphabet.key_table()[sym.0 as usize].chars().count() <= 1 {
                    continue;
                }
                ws.tags.push(sym);
            }
            for trans in lexicon.transitions(node_state, sym) {
                try_advance(lexicon, trans, lemma_at, weight, depth, ws);
            }
            if is_tag {
                ws.tags.pop();
            }
        }
    }
}

/// Take a single transition, which leaves the walk at `lemma_at` in the
/// lemma: push the output symbol, recurse, then undo on backtrack.
#[inline]
fn try_advance<T: Transducer>(
    lexicon: &T,
    trans: crate::transducer::symbol_transition::SymbolTransition,
    lemma_at: InputIndex,
    weight: Weight,
    depth: usize,
    ws: &mut WalkState<'_>,
) {
    let target = match trans.target() {
        Some(t) => t,
        None => return,
    };
    let output_sym = trans.symbol().unwrap_or(SymbolNumber::ZERO);
    let trans_w = trans.weight().unwrap_or(Weight::ZERO);

    let alphabet = lexicon.alphabet();
    let output_is_real = output_sym != SymbolNumber::ZERO && !alphabet.is_flag(output_sym);

    // Path-local cycle detection. Without it, flag-mediated cycles
    // and tag-cycles (compound-forming, etc.) blow up the search
    // exponentially. Different DAG-paths to the same target are still
    // explored: emission-time dedup by (surface, analysis) folds
    // duplicates afterwards.
    if !ws.on_path.insert(target) {
        return;
    }

    if output_is_real {
        ws.output_acc.push(output_sym);
    }

    walk(lexicon, target, lemma_at, weight + trans_w, depth + 1, ws);

    if output_is_real {
        ws.output_acc.pop();
    }
    ws.on_path.remove(&target);
}

/// Mutable state threaded through the recursive walk.
struct WalkState<'a> {
    lemma: &'a Reading,
    /// The input symbols after the lemma: the morphology tags.
    tags: Vec<SymbolNumber>,
    output_acc: Vec<SymbolNumber>,
    /// Flag-diacritic feature values, indexed by feature symbol number.
    /// Sized to `alphabet.state_size()`.
    flag_state: Vec<ValueNumber>,
    results: Vec<GenerationResult>,
    /// Emitted-result dedup keyed on (surface, analysis).
    seen: HashSet<(SmolStr, SmolStr)>,
    /// States currently on the root-to-here path; used to break cycles.
    on_path: HashSet<TransitionTableIndex>,
    /// Total recursive `walk` invocations so far; bounded by
    /// [`GeneratorConfig::max_iterations`].
    iterations: u64,
    config: GeneratorConfig,
}

/// Apply a flag-diacritic operation to the walker's flag state. See
/// `tree_node::TreeNode::apply_operation` in the speller for the
/// canonical implementation; this is a port that mutates in place
/// for use by the DFS walker, returning the previous value to enable
/// O(1) backtrack.
fn apply_flag(
    flag_state: &mut [ValueNumber],
    op: &FlagDiacriticOperation,
) -> Option<Option<ValueNumber>> {
    let idx = op.feature.0 as usize;
    match op.operation {
        FlagDiacriticOperator::PositiveSet => {
            let prev = flag_state[idx];
            flag_state[idx] = op.value;
            Some(Some(prev))
        }
        FlagDiacriticOperator::NegativeSet => {
            let prev = flag_state[idx];
            flag_state[idx] = op.value.invert();
            Some(Some(prev))
        }
        FlagDiacriticOperator::Require => {
            let ok = if op.value.0 == 0 {
                flag_state[idx] != ValueNumber(0)
            } else {
                flag_state[idx] == op.value
            };
            if ok { Some(None) } else { None }
        }
        FlagDiacriticOperator::Disallow => {
            let ok = if op.value.0 == 0 {
                flag_state[idx] == ValueNumber(0)
            } else {
                flag_state[idx] != op.value
            };
            if ok { Some(None) } else { None }
        }
        FlagDiacriticOperator::Clear => {
            let prev = flag_state[idx];
            flag_state[idx] = ValueNumber(0);
            Some(Some(prev))
        }
        FlagDiacriticOperator::Unification => {
            let f = flag_state[idx];
            if f.0 == 0 || f == op.value || (f.0 < 0 && f.invert() != op.value) {
                let prev = flag_state[idx];
                flag_state[idx] = op.value;
                Some(Some(prev))
            } else {
                None
            }
        }
    }
}

#[inline]
fn try_advance_with_flag<T: Transducer>(
    lexicon: &T,
    op: &FlagDiacriticOperation,
    trans: crate::transducer::symbol_transition::SymbolTransition,
    lemma_at: InputIndex,
    weight: Weight,
    depth: usize,
    ws: &mut WalkState<'_>,
) {
    let undo = match apply_flag(&mut ws.flag_state, op) {
        Some(u) => u,
        None => return,
    };
    try_advance(lexicon, trans, lemma_at, weight, depth, ws);
    if let Some(prev) = undo {
        ws.flag_state[op.feature.0 as usize] = prev;
    }
}
