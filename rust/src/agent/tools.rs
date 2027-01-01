//! Built-in safe tools implementing `BaseTool`.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::agent::{BaseTool, ToolResult};
use crate::cache::BaseCache;
use crate::error::Result;
use crate::hardware::BaseHardwareProbe;

/// Reports host CPU, RAM, accelerator, and compute tier telemetry.
pub struct SystemInfoTool {
    probe: Arc<dyn BaseHardwareProbe>,
}

impl SystemInfoTool {
    /// Creates a new `SystemInfoTool`.
    pub fn new(probe: Arc<dyn BaseHardwareProbe>) -> Self {
        Self { probe }
    }
}

#[async_trait]
impl BaseTool for SystemInfoTool {
    fn name(&self) -> &str {
        "system_info"
    }

    fn description(&self) -> &str {
        "Inspect current host hardware (CPU, RAM, accelerator, compute tier)"
    }

    fn parameters_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    async fn execute(&self, _arguments: Value) -> Result<ToolResult> {
        let hw = self.probe.probe();
        let output = format!(
            "OS: {}/{} | CPU: {} ({}P/{}L) | RAM: {:.2}/{:.2} GiB free | Accelerator: {} | Tier: {}",
            hw.os,
            hw.arch,
            hw.cpu_brand,
            hw.physical_cores,
            hw.logical_cores,
            hw.available_memory_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            hw.total_memory_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            hw.accelerator,
            hw.tier
        );
        Ok(ToolResult {
            name: self.name().to_string(),
            success: true,
            output,
        })
    }
}

/// Reports local disk cache utilization and hit ratio.
pub struct CacheStatsTool {
    cache: Arc<dyn BaseCache>,
}

impl CacheStatsTool {
    /// Creates a new `CacheStatsTool`.
    pub fn new(cache: Arc<dyn BaseCache>) -> Self {
        Self { cache }
    }
}

#[async_trait]
impl BaseTool for CacheStatsTool {
    fn name(&self) -> &str {
        "cache_stats"
    }

    fn description(&self) -> &str {
        "Inspect local model cache entries, disk utilization, and hit rate"
    }

    fn parameters_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    async fn execute(&self, _arguments: Value) -> Result<ToolResult> {
        let stats = self.cache.stats()?;
        let output = format!(
            "Entries: {} | Used: {:.1} MiB / {:.1} MiB | Hits: {} | Misses: {} ({:.0}% hit rate) | Evictions: {}",
            stats.entry_count,
            stats.total_bytes as f64 / (1024.0 * 1024.0),
            stats.max_bytes as f64 / (1024.0 * 1024.0),
            stats.hits,
            stats.misses,
            stats.hit_rate() * 100.0,
            stats.evictions
        );
        Ok(ToolResult {
            name: self.name().to_string(),
            success: true,
            output,
        })
    }
}

/// Evaluates arithmetic expressions (`+`, `-`, `*`, `/`, parentheses).
#[derive(Debug, Default)]
pub struct CalculatorTool;

impl CalculatorTool {
    /// Evaluates a precedence-aware arithmetic expression.
    pub fn eval_expr(expr: &str) -> std::result::Result<f64, String> {
        let tokens = tokenize(expr)?;
        let mut pos = 0usize;
        let val = parse_add_sub(&tokens, &mut pos)?;
        if pos != tokens.len() {
            return Err(format!("unexpected token '{}'", tokens[pos]));
        }
        Ok(val)
    }
}

fn tokenize(expr: &str) -> std::result::Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut num = String::new();
    for ch in expr.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            num.push(ch);
        } else if ch.is_whitespace() {
            if !num.is_empty() {
                tokens.push(std::mem::take(&mut num));
            }
        } else if matches!(ch, '+' | '-' | '*' | '/' | '(' | ')') {
            if !num.is_empty() {
                tokens.push(std::mem::take(&mut num));
            }
            tokens.push(ch.to_string());
        } else {
            return Err(format!("unsupported character '{ch}'"));
        }
    }
    if !num.is_empty() {
        tokens.push(num);
    }
    if tokens.is_empty() {
        return Err("empty expression".to_string());
    }
    Ok(tokens)
}

fn parse_add_sub(tokens: &[String], pos: &mut usize) -> std::result::Result<f64, String> {
    let mut left = parse_mul_div(tokens, pos)?;
    while *pos < tokens.len() {
        match tokens[*pos].as_str() {
            "+" => {
                *pos += 1;
                left += parse_mul_div(tokens, pos)?;
            }
            "-" => {
                *pos += 1;
                left -= parse_mul_div(tokens, pos)?;
            }
            _ => break,
        }
    }
    Ok(left)
}

fn parse_mul_div(tokens: &[String], pos: &mut usize) -> std::result::Result<f64, String> {
    let mut left = parse_primary(tokens, pos)?;
    while *pos < tokens.len() {
        match tokens[*pos].as_str() {
            "*" => {
                *pos += 1;
                left *= parse_primary(tokens, pos)?;
            }
            "/" => {
                *pos += 1;
                let rhs = parse_primary(tokens, pos)?;
                if rhs.abs() < f64::EPSILON {
                    return Err("division by zero".to_string());
                }
                left /= rhs;
            }
            _ => break,
        }
    }
    Ok(left)
}

fn parse_primary(tokens: &[String], pos: &mut usize) -> std::result::Result<f64, String> {
    if *pos >= tokens.len() {
        return Err("unexpected end of expression".to_string());
    }
    if tokens[*pos] == "-" {
        *pos += 1;
        return Ok(-parse_primary(tokens, pos)?);
    }
    if tokens[*pos] == "(" {
        *pos += 1;
        let val = parse_add_sub(tokens, pos)?;
        if *pos >= tokens.len() || tokens[*pos] != ")" {
            return Err("missing closing ')'".to_string());
        }
        *pos += 1;
        return Ok(val);
    }
    let val = tokens[*pos]
        .parse::<f64>()
        .map_err(|_| format!("invalid number '{}'", tokens[*pos]))?;
    *pos += 1;
    Ok(val)
}

#[async_trait]
impl BaseTool for CalculatorTool {
    fn name(&self) -> &str {
        "calculator"
    }

    fn description(&self) -> &str {
        "Evaluate an arithmetic expression (supports +, -, *, /, parentheses)"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "expression": { "type": "string", "description": "Arithmetic expression to compute" }
            },
            "required": ["expression"]
        })
    }

    async fn execute(&self, arguments: Value) -> Result<ToolResult> {
        let expr = arguments
            .get("expression")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match Self::eval_expr(expr) {
            Ok(val) => Ok(ToolResult {
                name: self.name().to_string(),
                success: true,
                output: format!("{val}"),
            }),
            Err(err) => Ok(ToolResult {
                name: self.name().to_string(),
                success: false,
                output: format!("error: {err}"),
            }),
        }
    }
}

/// Lists files and directories in a path (read-only).
#[derive(Debug, Default)]
pub struct ListDirTool;

#[async_trait]
impl BaseTool for ListDirTool {
    fn name(&self) -> &str {
        "list_dir"
    }

    fn description(&self) -> &str {
        "List files and subdirectories in a given path"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Directory path (defaults to '.')" }
            }
        })
    }

    async fn execute(&self, arguments: Value) -> Result<ToolResult> {
        let path_str = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(".");
        let path = Path::new(path_str);
        match fs::read_dir(path) {
            Ok(entries) => {
                let mut names: Vec<String> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        if e.path().is_dir() {
                            format!("{name}/")
                        } else {
                            name
                        }
                    })
                    .collect();
                names.sort();
                Ok(ToolResult {
                    name: self.name().to_string(),
                    success: true,
                    output: names.join("\n"),
                })
            }
            Err(err) => Ok(ToolResult {
                name: self.name().to_string(),
                success: false,
                output: format!("failed to list '{}': {err}", path.display()),
            }),
        }
    }
}

/// Reads a bounded snippet of a UTF-8 file (read-only).
#[derive(Debug)]
pub struct ReadFileTool {
    max_bytes: usize,
}

impl Default for ReadFileTool {
    fn default() -> Self {
        Self { max_bytes: 8192 }
    }
}

#[async_trait]
impl BaseTool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read up to 8 KiB of a local text file"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file to read" }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, arguments: Value) -> Result<ToolResult> {
        let Some(path_str) = arguments.get("path").and_then(|v| v.as_str()) else {
            return Ok(ToolResult {
                name: self.name().to_string(),
                success: false,
                output: "missing required 'path' argument".to_string(),
            });
        };
        match fs::read_to_string(path_str) {
            Ok(content) => {
                let output = if content.len() > self.max_bytes {
                    format!(
                        "{}\n... [truncated to {} bytes]",
                        &content[..self.max_bytes],
                        self.max_bytes
                    )
                } else {
                    content
                };
                Ok(ToolResult {
                    name: self.name().to_string(),
                    success: true,
                    output,
                })
            }
            Err(err) => Ok(ToolResult {
                name: self.name().to_string(),
                success: false,
                output: format!("failed to read '{path_str}': {err}"),
            }),
        }
    }
}
