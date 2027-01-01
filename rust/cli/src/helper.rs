//! Interactive `rustyline` helper providing Tab completion, live inline ghost hints,
//! syntax highlighting, and multi-line input validation for the Yggdryl `Shell`.

use std::borrow::Cow;
use std::sync::Arc;

use rustyline::completion::{Completer, Pair};
use rustyline::highlight::{CmdKind, Highlighter};
use rustyline::hint::{Hint, Hinter};
use rustyline::validate::{ValidationContext, ValidationResult, Validator};
use rustyline::{Context, Helper};

use yggdryl::model::ModelRegistry;

use crate::commands::COMMAND_SPECS;

const GOALS: &[&str] = &["balanced", "low_latency", "low_cost", "max_quality"];

/// Inline ghost hint returned by `ShellHelper::hint`.
#[derive(Debug, Clone)]
pub struct ShellHint {
    display: String,
    complete_up_to: usize,
}

impl Hint for ShellHint {
    fn display(&self) -> &str {
        &self.display
    }

    fn completion(&self) -> Option<&str> {
        if self.complete_up_to > 0 {
            Some(&self.display[..self.complete_up_to])
        } else {
            None
        }
    }
}

/// Interactive terminal helper backed by the live `ModelRegistry` and `COMMAND_SPECS`.
pub struct ShellHelper {
    registry: Arc<ModelRegistry>,
    color: bool,
}

impl ShellHelper {
    pub fn new(registry: Arc<ModelRegistry>, color: bool) -> Self {
        Self { registry, color }
    }

    fn model_ids(&self) -> Vec<String> {
        self.registry.list().into_iter().map(|s| s.id).collect()
    }

    fn arg_candidates(&self, cmd: &str) -> Vec<String> {
        match cmd {
            "model" | "m" | "improve" | "refine" | "shrink" | "finetune" | "ft"
            | "consolidate" | "distill" | "benchmark" | "bench" => self.model_ids(),
            "agent" | "agents" | "use" | "a" | "swarm" => {
                let mut opts = vec![
                    "list".to_string(),
                    "new".to_string(),
                    "fork".to_string(),
                    "template".to_string(),
                    "delete".to_string(),
                    "gc".to_string(),
                    "tree".to_string(),
                    "route".to_string(),
                    "optimize".to_string(),
                    "child".to_string(),
                    "delegate".to_string(),
                    "replicate".to_string(),
                ];
                opts.extend(self.model_ids());
                opts
            }
            "auto" | "autonomous" | "mode" => vec!["on".to_string(), "off".to_string()],
            "goal" | "optimize" | "route" => GOALS.iter().map(|s| s.to_string()).collect(),
            "tune" | "gen" => vec![
                "precise".to_string(),
                "balanced".to_string(),
                "creative".to_string(),
                "temp".to_string(),
                "tokens".to_string(),
                "reset".to_string(),
            ],
            "config" | "cfg" | "settings" => vec![
                "show".to_string(),
                "set".to_string(),
                "save".to_string(),
                "reset".to_string(),
            ],
            "cache" => vec!["clear".to_string()],
            "memory" | "mem" | "ai" => vec!["compact".to_string()],
            "dram" | "spill" => vec!["gc".to_string()],
            "help" | "h" | "?" => COMMAND_SPECS.iter().map(|s| s.name.to_string()).collect(),
            _ => Vec::new(),
        }
    }

    fn second_arg_candidates(&self, cmd: &str, first_arg: &str) -> Vec<String> {
        match (cmd, first_arg) {
            ("config" | "cfg" | "settings", "set") => yggdryl::config::CONFIG_KEYS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ("agent" | "agents" | "use" | "a", "child") => vec![
                "list".to_string(),
                "create".to_string(),
                "update".to_string(),
                "delete".to_string(),
            ],
            ("improve" | "refine" | "shrink" | "finetune" | "ft", _) => vec![
                "yggdryl_tuned".to_string(),
                "balanced".to_string(),
                "compact".to_string(),
                "ultra_shrink".to_string(),
                "high_fidelity".to_string(),
            ],
            _ => Vec::new(),
        }
    }
}

impl Helper for ShellHelper {}

impl Completer for ShellHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let up_to = &line[..pos];
        let trimmed_start = up_to.trim_start();
        let leading_ws = up_to.len() - trimmed_start.len();

        if !trimmed_start.starts_with('/') {
            return Ok((pos, Vec::new()));
        }

        let after_slash = &trimmed_start[1..];
        // Still typing the command name (no space yet)
        if !after_slash.contains(char::is_whitespace) {
            let prefix = after_slash.to_ascii_lowercase();
            let matches: Vec<Pair> = COMMAND_SPECS
                .iter()
                .filter(|s| s.name.starts_with(&prefix))
                .map(|s| {
                    let replacement = if s.args.is_empty() {
                        format!("/{}", s.name)
                    } else {
                        format!("/{} ", s.name)
                    };
                    let display = if s.args.is_empty() {
                        format!("/{:<14} {}", s.name, s.summary)
                    } else {
                        format!("/{} {:<12} {}", s.name, s.args, s.summary)
                    };
                    Pair {
                        display,
                        replacement,
                    }
                })
                .collect();
            return Ok((leading_ws, matches));
        }

        // Completing arguments after `/cmd `
        let Some(space_idx) = after_slash.find(char::is_whitespace) else {
            return Ok((pos, Vec::new()));
        };
        let cmd = after_slash[..space_idx].to_ascii_lowercase();
        let arg_part = &after_slash[space_idx..];
        let arg_trimmed = arg_part.trim_start();
        let arg_start = leading_ws + 1 + space_idx + (arg_part.len() - arg_trimmed.len());

        // Second argument token (e.g. `/config set <TAB>` or `/finetune smollm2-135m-q4 <TAB>`)
        if let Some(sp2) = arg_trimmed.find(char::is_whitespace) {
            let first = arg_trimmed[..sp2].to_ascii_lowercase();
            let rest2 = &arg_trimmed[sp2..];
            let second_trimmed = rest2.trim_start();
            if second_trimmed.contains(char::is_whitespace) {
                return Ok((pos, Vec::new()));
            }
            let second_start = arg_start + sp2 + (rest2.len() - second_trimmed.len());
            let needle = second_trimmed.to_ascii_lowercase();
            let matches: Vec<Pair> = self
                .second_arg_candidates(&cmd, &first)
                .into_iter()
                .filter(|c| c.to_ascii_lowercase().starts_with(&needle))
                .map(|c| Pair {
                    display: c.clone(),
                    replacement: c,
                })
                .collect();
            return Ok((second_start, matches));
        }

        let needle = arg_trimmed.to_ascii_lowercase();
        let matches: Vec<Pair> = self
            .arg_candidates(&cmd)
            .into_iter()
            .filter(|c| c.to_ascii_lowercase().starts_with(&needle))
            .map(|c| Pair {
                display: c.clone(),
                replacement: c,
            })
            .collect();

        Ok((arg_start, matches))
    }
}

impl Hinter for ShellHelper {
    type Hint = ShellHint;

    fn hint(&self, line: &str, pos: usize, _ctx: &Context<'_>) -> Option<ShellHint> {
        if pos != line.len() {
            return None;
        }
        let trimmed = line.trim_start();
        if !trimmed.starts_with('/') {
            return None;
        }

        let after_slash = &trimmed[1..];
        if after_slash.is_empty() {
            return Some(ShellHint {
                display: "help · /models · /guide · /doctor  (Tab to complete)".to_string(),
                complete_up_to: 0,
            });
        }

        if !after_slash.contains(char::is_whitespace) {
            let prefix = after_slash.to_ascii_lowercase();
            let spec = COMMAND_SPECS.iter().find(|s| s.name.starts_with(&prefix))?;
            let suffix = &spec.name[prefix.len()..];
            if suffix.is_empty() && !spec.args.is_empty() {
                return Some(ShellHint {
                    display: format!(" {}", spec.args),
                    complete_up_to: 0,
                });
            }
            if !suffix.is_empty() {
                let extra = if spec.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", spec.args)
                };
                return Some(ShellHint {
                    display: format!("{suffix}{extra}"),
                    complete_up_to: suffix.len(),
                });
            }
            return None;
        }

        // Argument inline ghost hint
        let space_idx = after_slash.find(char::is_whitespace)?;
        let cmd = after_slash[..space_idx].to_ascii_lowercase();
        let arg = after_slash[space_idx..].trim_start();
        if arg.contains(char::is_whitespace) {
            return None;
        }

        let candidates = self.arg_candidates(&cmd);
        if arg.is_empty() {
            let first = candidates.first()?;
            return Some(ShellHint {
                display: first.clone(),
                complete_up_to: first.len(),
            });
        }

        let needle = arg.to_ascii_lowercase();
        let matched = candidates
            .into_iter()
            .find(|c| c.to_ascii_lowercase().starts_with(&needle) && c.len() > arg.len())?;
        let suffix = matched[arg.len()..].to_string();
        let len = suffix.len();
        Some(ShellHint {
            display: suffix,
            complete_up_to: len,
        })
    }
}

impl Highlighter for ShellHelper {
    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
        if !self.color {
            return Cow::Borrowed(line);
        }
        let trimmed = line.trim_start();
        if !trimmed.starts_with('/') {
            return Cow::Borrowed(line);
        }
        let lead = &line[..line.len() - trimmed.len()];
        match trimmed.find(char::is_whitespace) {
            Some(idx) => {
                let cmd = &trimmed[..idx];
                let rest = &trimmed[idx..];
                Cow::Owned(format!("{lead}\x1b[1;36m{cmd}\x1b[0m{rest}"))
            }
            None => Cow::Owned(format!("{lead}\x1b[1;36m{trimmed}\x1b[0m")),
        }
    }

    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        if self.color {
            Cow::Owned(format!("\x1b[2m{hint}\x1b[0m"))
        } else {
            Cow::Borrowed(hint)
        }
    }

    fn highlight_char(&self, line: &str, _pos: usize, _kind: CmdKind) -> bool {
        self.color && line.trim_start().starts_with('/')
    }
}

impl Validator for ShellHelper {
    fn validate(&self, ctx: &mut ValidationContext<'_>) -> rustyline::Result<ValidationResult> {
        let input = ctx.input();
        // Trailing backslash continues onto next line cleanly
        if input.ends_with('\\') && !input.ends_with("\\\\") {
            return Ok(ValidationResult::Incomplete);
        }
        // Unclosed triple-backtick code fence continues onto next line cleanly
        let fence_count = input.matches("```").count();
        if fence_count % 2 == 1 {
            return Ok(ValidationResult::Incomplete);
        }
        Ok(ValidationResult::Valid(None))
    }
}
