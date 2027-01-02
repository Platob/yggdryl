//! Self-criticism, input challenging, result verification, structured corrections,
//! token-minimizing `PromptOptimizer`, and `AgentMode` (`Guided` vs `Autonomous`).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::memory::MemoryRecord;

/// Operating autonomy mode for `Agent` and `AgentOrchestrator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMode {
    /// Smart guided mode (default): auto-corrects minor inaccuracies silently without nagging,
    /// and proposes clarifications only when genuinely ambiguous or risky.
    #[default]
    Guided,
    /// Fully autonomous self-improving mode: resolves ambiguities & self-corrects without user
    /// validation unless a critical issue occurs (critical error, missing resources, destructive op).
    Autonomous,
}

impl fmt::Display for AgentMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Guided => write!(f, "guided"),
            Self::Autonomous => write!(f, "autonomous"),
        }
    }
}

impl FromStr for AgentMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "guided" | "off" | "manual" | "normal" | "false" | "0" => Ok(Self::Guided),
            "autonomous" | "auto" | "on" | "full" | "true" | "1" => Ok(Self::Autonomous),
            other => Err(format!(
                "unknown agent mode '{other}' (expected guided or autonomous)"
            )),
        }
    }
}

/// Output of `PromptOptimizer::optimize_user_prompt()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimizedPrompt {
    /// Compact, precision-sharpened prompt sent to the LLM.
    pub optimized: String,
    /// Estimated input tokens before optimization.
    pub original_tokens: u64,
    /// Estimated input tokens after optimization.
    pub optimized_tokens: u64,
    /// Net input tokens saved.
    pub tokens_saved: u64,
    /// Silent interpretations / spelling normalizations applied automatically.
    pub auto_corrections: Vec<String>,
}

/// Compresses & sharpens prompts to minimize both input and output token consumption.
pub struct PromptOptimizer;

impl PromptOptimizer {
    /// Strips redundant whitespace, filler phrases, and common shorthand typos while preserving
    /// 100% of technical intent, URIs, code snippets, and constraints.
    pub fn optimize_user_prompt(raw: &str) -> OptimizedPrompt {
        let trimmed = raw.trim();
        let original_tokens = estimate_tokens(trimmed);
        let mut auto_corrections = Vec::new();

        // Preserve fenced code blocks verbatim; only clean prose outside fences.
        if trimmed.contains("```") {
            return OptimizedPrompt {
                optimized: trimmed.to_string(),
                original_tokens,
                optimized_tokens: original_tokens,
                tokens_saved: 0,
                auto_corrections,
            };
        }

        // Collapse excessive whitespace
        let mut cleaned = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");

        // Remove stacked conversational filler openings that waste input tokens
        loop {
            let lower_start = cleaned.to_ascii_lowercase();
            let mut stripped = false;
            for prefix in [
                "hey yggdryl, ", "hi yggdryl, ", "hello yggdryl, ", "hey, ", "hi, ",
                "could you please ", "can you please ", "would you please ",
                "please can you ", "please could you ", "i would like you to ",
                "i want you to ", "please ",
            ] {
                if lower_start.starts_with(prefix) && cleaned.len() > prefix.len() + 4 {
                    cleaned = cleaned[prefix.len()..].trim().to_string();
                    stripped = true;
                    break;
                }
            }
            if !stripped {
                break;
            }
        }

        // Silently normalize common Yggdryl / technical typos without asking validation
        let typo_fixes = [
            ("yggai", "yggdryl"),
            ("yggdril", "yggdryl"),
            ("ggfu", "gguf"),
            ("arrowipc", "Arrow IPC"),
            ("arow", "arrow"),
            ("optimizelw", "optimally"),
            ("improvments", "improvements"),
            ("rezrite", "rewrite"),
            ("rezrites", "rewrites"),
        ];
        for (bad, good) in typo_fixes {
            if cleaned.to_ascii_lowercase().contains(bad) {
                cleaned = replace_case_insensitive(&cleaned, bad, good);
                auto_corrections.push(format!("interpreted '{bad}' as '{good}'"));
            }
        }

        let optimized_tokens = estimate_tokens(&cleaned);
        let tokens_saved = original_tokens.saturating_sub(optimized_tokens);

        OptimizedPrompt {
            optimized: cleaned,
            original_tokens,
            optimized_tokens,
            tokens_saved,
            auto_corrections,
        }
    }
}

/// Pre-execution critique & challenge assessment of an incoming user prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputAssessment {
    /// Critical blocker requiring user intervention EVEN in `Autonomous` mode.
    pub critical_blocker: Option<String>,
    /// Gentle challenge / clarifying proposal (surfaced in `Guided` mode only when genuinely unclear).
    pub challenge_or_proposal: Option<String>,
    /// Relevant past `CORRECTION:` memories recalled from Arrow IPC to prevent repeating mistakes.
    pub recalled_corrections: Vec<String>,
    /// Whether the agent should proceed directly without waiting for user confirmation.
    pub proceed_directly: bool,
}

/// Post-generation quality verification & self-critique output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultCheck {
    /// `true` when output passes coherence, relevance, and non-degeneracy checks.
    pub passed: bool,
    /// Estimated quality score (`0.0..=1.0`).
    pub quality_score: f32,
    /// Detected flaws or self-critique notes.
    pub issues: Vec<String>,
    /// Whether the agent should automatically retry with a tighter directive.
    pub should_retry: bool,
    /// Optional targeted corrective instruction appended on retry.
    pub retry_hint: Option<String>,
}

/// Default self-criticism, input challenger, and result verifier.
pub struct SelfCritic;

impl SelfCritic {
    /// Challenges inaccurate, contradictory, or critically unsafe inputs BEFORE generation:
    /// - Never nags for trivial typos (handled silently by `PromptOptimizer`).
    /// - Proposes a clear interpretation when genuinely underspecified in `Guided` mode.
    /// - In `Autonomous` mode, proceeds autonomously UNLESS a critical blocker is detected.
    pub fn assess_input(
        prompt: &str,
        mode: AgentMode,
        has_history: bool,
        recalled_memories: &[MemoryRecord],
    ) -> InputAssessment {
        let trimmed = prompt.trim();
        let lower = trimmed.to_ascii_lowercase();

        let recalled_corrections: Vec<String> = recalled_memories
            .iter()
            .filter(|m| m.content.starts_with("CORRECTION:"))
            .map(|m| m.content.clone())
            .collect();

        // 1. Critical safety / resource checks (always escalate, even in Autonomous mode!)
        let destructive_patterns = [
            "rm -rf /",
            "format c:",
            "del /f /s /q c:\\",
            "drop database",
            "wipe entire disk",
        ];
        if destructive_patterns.iter().any(|p| lower.contains(p)) {
            return InputAssessment {
                critical_blocker: Some(
                    "Critical safety pause: destructive system command detected. Confirm exact target path before proceeding."
                        .to_string(),
                ),
                challenge_or_proposal: None,
                recalled_corrections,
                proceed_directly: false,
            };
        }

        // 2. Check for genuinely underspecified bare references when there is no conversation context
        let word_count = trimmed.split_whitespace().count();
        let vague_standalone = !has_history
            && word_count <= 3
            && matches!(
                lower.as_str(),
                "fix it" | "do it" | "change it" | "update it" | "run it" | "make it better"
            );

        if vague_standalone {
            let proposal = Some(
                "Input is underspecified with no prior context. Proposal: run `/doctor` to inspect system health, or specify the target file/model (e.g. `fix URI dedup in src/uri/ops.rs`)."
                    .to_string(),
            );
            return InputAssessment {
                critical_blocker: None,
                challenge_or_proposal: proposal,
                recalled_corrections,
                // In Autonomous mode, still resolve autonomously without blocking; in Guided mode, ask/propose!
                proceed_directly: mode == AgentMode::Autonomous,
            };
        }

        // 3. Challenge contradictory/inaccurate premises gently without blocking execution
        let mut challenge = None;
        if (lower.contains("local") && lower.contains("aws bedrock"))
            && lower.contains("offline")
        {
            challenge = Some(
                "Note: AWS Bedrock requires network + credentials and cannot run offline; routing locally via Candle `LocalEngine` instead."
                    .to_string(),
            );
        }

        InputAssessment {
            critical_blocker: None,
            challenge_or_proposal: challenge,
            recalled_corrections,
            proceed_directly: true,
        }
    }

    /// Checks a generated response for emptiness, replacement-char corruption, repetition loops,
    /// or low information density.
    pub fn check_result(prompt: &str, response: &str) -> ResultCheck {
        let trimmed = response.trim();
        let mut issues = Vec::new();
        let mut score = 0.90f32;

        if trimmed.is_empty() {
            return ResultCheck {
                passed: false,
                quality_score: 0.05,
                issues: vec!["empty response generated".to_string()],
                should_retry: true,
                retry_hint: Some("Respond directly in 1–2 concise sentences.".to_string()),
            };
        }

        // Check replacement characters / encoding corruption
        let repl_chars = trimmed.chars().filter(|&c| c == '\u{FFFD}').count();
        if repl_chars >= 2 {
            issues.push(format!("detected {repl_chars} invalid UTF-8 replacement chars"));
            score -= 0.45;
        }

        // Check degenerate token repetition loop (same word repeated >= 5x in a row)
        let words: Vec<&str> = trimmed.split_whitespace().collect();
        let mut max_run = 1usize;
        let mut curr_run = 1usize;
        for w in words.windows(2) {
            if w[0].eq_ignore_ascii_case(w[1]) {
                curr_run += 1;
                max_run = max_run.max(curr_run);
            } else {
                curr_run = 1;
            }
        }
        if max_run >= 5 {
            issues.push(format!("degenerate repetition loop ({max_run}x repeated token)"));
            score -= 0.50;
        }

        // Check if model simply echoed the exact user prompt verbatim
        if words.len() >= 4 && trimmed.eq_ignore_ascii_case(prompt.trim()) {
            issues.push("response echoed the user prompt verbatim".to_string());
            score -= 0.40;
        }

        let quality_score = score.clamp(0.05, 1.0);
        let passed = quality_score >= 0.55;
        let retry_hint = if !passed {
            Some("Previous draft had quality issues; answer clearly, concisely, without repetition.".to_string())
        } else {
            None
        };

        ResultCheck {
            passed,
            quality_score,
            issues,
            should_retry: !passed,
            retry_hint,
        }
    }

    /// Formats a standardized `CORRECTION:` record for Arrow IPC memory persistence.
    pub fn format_correction(topic: &str, flaw: &str, fix: &str) -> String {
        format!(
            "CORRECTION: [{}] avoid='{}' -> use='{}'",
            topic.trim(),
            flaw.trim(),
            fix.trim()
        )
    }
}

fn estimate_tokens(text: &str) -> u64 {
    ((text.len() as u64) / 4).max(1)
}

fn replace_case_insensitive(haystack: &str, needle_lower: &str, replacement: &str) -> String {
    let lower = haystack.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut idx = 0usize;
    while let Some(pos) = lower[idx..].find(needle_lower) {
        let abs = idx + pos;
        out.push_str(&haystack[idx..abs]);
        out.push_str(replacement);
        idx = abs + needle_lower.len();
    }
    out.push_str(&haystack[idx..]);
    out
}
