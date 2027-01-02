//! Speculative decoding drafter trait (`BaseSpeculativeDrafter`), zero-VRAM N-gram
//! `PromptLookupDrafter`, and verification throughput telemetry (`SpeculativeVerifyStats`).

use serde::{Deserialize, Serialize};

use crate::model::SpeculativeMethod;

/// Cumulative draft-and-verify acceptance statistics across speculative decoding rounds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeculativeVerifyStats {
    /// Total draft continuation tokens proposed across all rounds.
    pub drafted_tokens: u64,
    /// Total draft tokens accepted by the target model verification pass.
    pub accepted_tokens: u64,
    /// Total target verification forward passes executed.
    pub rounds: u64,
}

impl SpeculativeVerifyStats {
    /// Records one speculative draft-and-verify round.
    pub fn record_round(&mut self, drafted: usize, accepted: usize) {
        self.drafted_tokens = self.drafted_tokens.saturating_add(drafted as u64);
        self.accepted_tokens = self
            .accepted_tokens
            .saturating_add(accepted.min(drafted) as u64);
        self.rounds = self.rounds.saturating_add(1);
    }

    /// Fraction of drafted tokens accepted by target verification (`0.0..=1.0`).
    pub fn acceptance_rate(&self) -> f64 {
        if self.drafted_tokens == 0 {
            0.0
        } else {
            (self.accepted_tokens as f64) / (self.drafted_tokens as f64)
        }
    }

    /// Effective tokens emitted per target verification pass (`>= 1.0`, since each verification
    /// pass always yields `accepted_draft_tokens + 1` target/bonus token).
    pub fn effective_speedup(&self) -> f64 {
        if self.rounds == 0 {
            1.0
        } else {
            ((self.rounds.saturating_add(self.accepted_tokens)) as f64) / (self.rounds as f64)
        }
    }
}

/// Domain-owned trait for speculative continuation drafters (`PromptLookup`, `Mtp`, `DFlash`, etc.).
pub trait BaseSpeculativeDrafter: Send + Sync {
    /// Speculative decoding method identifier.
    fn method(&self) -> SpeculativeMethod;

    /// Proposes up to `max_draft_tokens` speculative continuation tokens given `context_tokens`
    /// (concatenation of prompt tokens and tokens generated so far).
    fn draft_tokens(&self, context_tokens: &[u32], max_draft_tokens: usize) -> Vec<u32>;
}

/// Zero-VRAM N-gram suffix-matching drafter scanning prompt + generated token history from
/// most-recent occurrence backwards to propose `K` continuation tokens on repetitive code, JSON, and SQL.
#[derive(Debug, Clone)]
pub struct PromptLookupDrafter {
    max_ngram: usize,
    min_ngram: usize,
    default_draft_k: usize,
}

impl Default for PromptLookupDrafter {
    fn default() -> Self {
        Self::new(4, 2, 5)
    }
}

impl PromptLookupDrafter {
    /// Creates a `PromptLookupDrafter` matching suffixes from `max_ngram` down to `min_ngram`.
    pub fn new(max_ngram: usize, min_ngram: usize, default_draft_k: usize) -> Self {
        let min_n = min_ngram.max(1);
        let max_n = max_ngram.max(min_n);
        Self {
            max_ngram: max_n,
            min_ngram: min_n,
            default_draft_k: default_draft_k.max(1),
        }
    }

    /// Configured default speculative draft length `K`.
    pub const fn default_draft_k(&self) -> usize {
        self.default_draft_k
    }

    /// Verifies `drafted` tokens against `target_tokens_at_positions` (length `drafted.len() + 1`,
    /// where entry `i` is the target model's sampled token after prefix position `i`), updating
    /// `stats` and returning `(emitted_tokens, accepted_draft_count)`.
    pub fn verify_draft_round(
        drafted: &[u32],
        target_tokens_at_positions: &[u32],
        stats: &mut SpeculativeVerifyStats,
    ) -> (Vec<u32>, usize) {
        if drafted.is_empty() || target_tokens_at_positions.is_empty() {
            let mut out = Vec::new();
            if let Some(&first) = target_tokens_at_positions.first() {
                out.push(first);
            }
            return (out, 0);
        }

        let check_len = drafted.len().min(target_tokens_at_positions.len());
        let mut emitted = Vec::with_capacity(check_len + 1);
        let mut accepted = 0usize;

        for i in 0..check_len {
            let target_tok = target_tokens_at_positions[i];
            if drafted[i] == target_tok {
                emitted.push(drafted[i]);
                accepted += 1;
            } else {
                emitted.push(target_tok);
                stats.record_round(drafted.len(), accepted);
                return (emitted, accepted);
            }
        }

        if target_tokens_at_positions.len() > check_len {
            emitted.push(target_tokens_at_positions[check_len]);
        }
        stats.record_round(drafted.len(), accepted);
        (emitted, accepted)
    }
}

impl BaseSpeculativeDrafter for PromptLookupDrafter {
    fn method(&self) -> SpeculativeMethod {
        SpeculativeMethod::PromptLookup
    }

    fn draft_tokens(&self, context_tokens: &[u32], max_draft_tokens: usize) -> Vec<u32> {
        let k = if max_draft_tokens == 0 {
            return Vec::new();
        } else {
            max_draft_tokens
        };
        let len = context_tokens.len();
        if len <= self.min_ngram {
            return Vec::new();
        }

        let upper_n = self.max_ngram.min(len - 1);
        if upper_n < self.min_ngram {
            return Vec::new();
        }

        for n in (self.min_ngram..=upper_n).rev() {
            let needle = &context_tokens[len - n..];
            let last_start = len - n - 1;
            for pos in (0..=last_start).rev() {
                if &context_tokens[pos..pos + n] == needle {
                    let cont_start = pos + n;
                    let cont_end = (cont_start + k).min(len);
                    if cont_end > cont_start {
                        return context_tokens[cont_start..cont_end].to_vec();
                    }
                }
            }
        }

        Vec::new()
    }
}
