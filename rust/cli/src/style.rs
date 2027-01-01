//! Lightweight zero-dependency ANSI terminal styling, progress bars, and TTY spinner.
//!
//! Automatically respects `NO_COLOR`, `CLICOLOR=0`, and `IsTerminal` so piped output
//! and automated tests stay crisp and escape-code free.

use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Adaptive terminal theme (styled on interactive TTYs, clean plain text otherwise).
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub color: bool,
    pub unicode: bool,
}

impl Theme {
    /// Detects whether stdout supports ANSI colors and Unicode box drawing.
    pub fn detect() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some()
            || std::env::var("CLICOLOR").map(|v| v == "0").unwrap_or(false)
            || std::env::var("TERM")
                .map(|v| v.eq_ignore_ascii_case("dumb"))
                .unwrap_or(false);
        let is_tty = io::stdout().is_terminal();
        Self {
            color: is_tty && !no_color,
            unicode: true,
        }
    }

    /// Plain text theme with no ANSI escape sequences (ideal for pipes and tests).
    pub const fn plain() -> Self {
        Self {
            color: false,
            unicode: true,
        }
    }

    /// Forces ANSI styling on (used when explicitly targeting an interactive prompt).
    pub const fn styled() -> Self {
        Self {
            color: true,
            unicode: true,
        }
    }

    pub fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn bold(&self, text: &str) -> String {
        self.paint("1", text)
    }

    pub fn dim(&self, text: &str) -> String {
        self.paint("2", text)
    }

    pub fn cyan(&self, text: &str) -> String {
        self.paint("36", text)
    }

    pub fn bold_cyan(&self, text: &str) -> String {
        self.paint("1;36", text)
    }

    pub fn green(&self, text: &str) -> String {
        self.paint("32", text)
    }

    pub fn bold_green(&self, text: &str) -> String {
        self.paint("1;32", text)
    }

    pub fn yellow(&self, text: &str) -> String {
        self.paint("33", text)
    }

    pub fn red(&self, text: &str) -> String {
        self.paint("31", text)
    }

    pub fn bold_red(&self, text: &str) -> String {
        self.paint("1;31", text)
    }

    pub fn magenta(&self, text: &str) -> String {
        self.paint("35", text)
    }

    /// Renders a clean section heading (`▸ Title`).
    pub fn section(&self, title: &str) -> String {
        format!("{} {}", self.bold_cyan("▸"), self.bold(title))
    }

    /// Renders an aligned key-value line.
    pub fn kv(&self, key: &str, val: &str) -> String {
        format!("  {} {}", self.dim(&format!("{key:<12}")), val)
    }

    /// Renders a subtle guided hint footer line.
    pub fn tip(&self, msg: &str) -> String {
        self.dim(&format!("  Tip: {msg}"))
    }

    /// Status badges for diagnostics and tables.
    pub fn ok(&self, label: &str) -> String {
        format!("{} {label}", self.bold_green("✓"))
    }

    pub fn warn(&self, label: &str) -> String {
        format!("{} {label}", self.yellow("⚠"))
    }

    pub fn err(&self, label: &str) -> String {
        format!("{} {label}", self.bold_red("✗"))
    }

    /// Renders a sleek Unicode progress bar (`██████░░░░ 60%`) with adaptive threshold color.
    pub fn bar(&self, used: u64, total: u64, width: usize) -> String {
        let ratio = if total == 0 {
            0.0
        } else {
            (used as f64 / total as f64).clamp(0.0, 1.0)
        };
        let filled = ((ratio * width as f64).round() as usize).min(width);
        let empty = width.saturating_sub(filled);
        let pct = (ratio * 100.0).round() as u32;

        let fill_str = "█".repeat(filled);
        let empty_str = "░".repeat(empty);
        let colored_fill = if ratio >= 0.90 {
            self.red(&fill_str)
        } else if ratio >= 0.70 {
            self.yellow(&fill_str)
        } else {
            self.green(&fill_str)
        };
        format!("{colored_fill}{} {:>3}%", self.dim(&empty_str), pct)
    }

    /// Renders a compact rounded card header.
    pub fn card(&self, title: &str, subtitle: &str, rows: &[(&str, String)]) -> String {
        let width = 64usize;
        let top = format!("╭{}╮", "─".repeat(width));
        let bot = format!("╰{}╯", "─".repeat(width));
        let title_plain_len = title.chars().count() + 3 + subtitle.chars().count();
        let pad = width.saturating_sub(title_plain_len + 3);
        let header_line = format!(
            "{}  {} {} {}{} {}",
            self.bold_cyan("│"),
            self.bold(title),
            self.dim("·"),
            self.dim(subtitle),
            " ".repeat(pad),
            self.bold_cyan("│")
        );

        let mut lines = vec![self.bold_cyan(&top), header_line, self.bold_cyan(&bot)];
        for (k, v) in rows {
            lines.push(self.kv(k, v));
        }
        lines.join("\n")
    }
}

/// Human-friendly byte formatter (`512 B`, `14.2 KiB`, `23.6 MiB`, `15.4 GiB`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Human-friendly latency formatter (`14 ms`, `1.42 s`).
pub fn format_duration_ms(ms: u64) -> String {
    if ms >= 1_000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

/// Non-blocking TTY braille spinner that cleanly erases its line when stopped.
pub struct Spinner {
    active: Arc<AtomicBool>,
    enabled: bool,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Spinner {
    /// Starts an animated spinner if `enabled` (interactive TTY).
    pub fn start(message: impl Into<String>, enabled: bool) -> Self {
        let active = Arc::new(AtomicBool::new(enabled));
        if !enabled {
            return Self {
                active,
                enabled: false,
                handle: None,
            };
        }

        let msg = message.into();
        let flag = Arc::clone(&active);
        let handle = tokio::spawn(async move {
            const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let mut idx = 0usize;
            while flag.load(Ordering::Relaxed) {
                let frame = FRAMES[idx % FRAMES.len()];
                eprint!("\r\x1b[2K\x1b[36m{frame}\x1b[0m \x1b[2m{msg}\x1b[0m");
                let _ = io::stderr().flush();
                idx = idx.wrapping_add(1);
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        });

        Self {
            active,
            enabled: true,
            handle: Some(handle),
        }
    }

    /// Returns a stop-flag clone so a streaming callback can instantly dismiss the spinner on token #1.
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.active)
    }

    /// Stops the spinner and erases the line cleanly.
    pub fn stop(mut self) {
        if self.enabled && self.active.swap(false, Ordering::SeqCst) {
            eprint!("\r\x1b[2K");
            let _ = io::stderr().flush();
        }
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        if self.enabled && self.active.swap(false, Ordering::SeqCst) {
            eprint!("\r\x1b[2K");
            let _ = io::stderr().flush();
        }
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}
