//! Compact Agent-to-Agent (`A2AMessage`) zero-noise wire language (with Iceberg branch,
//! 64-bit nanosecond timestamp & snapshot lineage) and centralized streaming `ReflectionHub`
//! shared across root, spawned, and self-replicated agents.

use std::collections::VecDeque;
use std::fmt;
use std::str::FromStr;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::error::{Error, Result};
use crate::iceberg::{
    MAIN_BRANCH, NANOS_PER_MILLI, monotonic_now_ns, normalize_branch_name, normalize_to_nanos,
};
use crate::llm::SessionStats;

/// Compact Agent-to-Agent operation code (2–4 ASCII chars, zero verbose English overhead).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum A2AOp {
    /// Delegate a task to a specialized agent (`DO`).
    Do,
    /// Return a verified compact result (`OK`).
    Ok,
    /// Emit a self-critique or correction (`CRIT`).
    Crit,
    /// Broadcast a learned reflection/lesson (`RFL`).
    Rfl,
    /// Request worker self-replication (`REP`).
    Rep,
    /// Create or switch an Iceberg memory branch (`BR`).
    Br,
    /// Commit or reference an Iceberg v3 snapshot checkpoint (`SNAP`).
    Snap,
    /// Merge an Iceberg memory branch into target branch (`MRG`).
    Mrg,
    /// Exchange adaptive auto-compressed Apache Arrow IPC tabular data (`DATA`).
    Data,
    /// Critical escalation requiring user/operator attention (`ERR`).
    Err,
}

impl fmt::Display for A2AOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Do => write!(f, "DO"),
            Self::Ok => write!(f, "OK"),
            Self::Crit => write!(f, "CRIT"),
            Self::Rfl => write!(f, "RFL"),
            Self::Rep => write!(f, "REP"),
            Self::Br => write!(f, "BR"),
            Self::Snap => write!(f, "SNAP"),
            Self::Mrg => write!(f, "MRG"),
            Self::Data => write!(f, "DATA"),
            Self::Err => write!(f, "ERR"),
        }
    }
}

impl FromStr for A2AOp {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "DO" => Ok(Self::Do),
            "OK" => Ok(Self::Ok),
            "CRIT" => Ok(Self::Crit),
            "RFL" => Ok(Self::Rfl),
            "REP" => Ok(Self::Rep),
            "BR" => Ok(Self::Br),
            "SNAP" => Ok(Self::Snap),
            "MRG" => Ok(Self::Mrg),
            "DATA" => Ok(Self::Data),
            "ERR" => Ok(Self::Err),
            other => Err(Error::Agent(format!("unknown A2A op '{other}'"))),
        }
    }
}

/// Token-minimal Agent-to-Agent wire message carrying 64-bit nanosecond UTC timestamp,
/// active memory branch, and optional Iceberg v3 snapshot ID:
/// `@A2A|1|DO|root>code.rust|m1|coding|c=0.92|t=64;b=main;ts=1798790000000000000|payload`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct A2AMessage {
    /// Short correlation ID (e.g. `"m1"`).
    pub id: String,
    /// Operation code.
    pub op: A2AOp,
    /// Sender agent ID.
    pub from: String,
    /// Receiver agent ID (or `"*"` broadcast).
    pub to: String,
    /// Semantic domain tag (e.g. `"coding"`, `"math"`, `"sysops"`).
    pub domain: String,
    /// Confidence score (`0.0..=1.0`).
    pub confidence: f32,
    /// Output token budget hint (`0` = default).
    pub max_tokens: usize,
    /// Active Iceberg memory branch (`"main"` by default).
    #[serde(default = "default_branch")]
    pub branch: String,
    /// Monotonic 64-bit UTC nanosecond timestamp for causal audit ordering.
    #[serde(default = "monotonic_now_ns", alias = "timestamp_us")]
    pub timestamp_ns: i64,
    /// Optional committed Iceberg v3 snapshot ID associated with this exchange.
    #[serde(default)]
    pub snapshot_id: Option<i64>,
    /// Compressed instruction or result payload (pipe/newline escaped).
    pub payload: String,
}

fn default_branch() -> String {
    MAIN_BRANCH.to_string()
}

impl A2AMessage {
    /// Creates a compact `DO` delegation message stamped with monotonic 64-bit nanosecond timestamp.
    pub fn delegate(
        id: impl Into<String>,
        from: impl Into<String>,
        to: impl Into<String>,
        domain: impl Into<String>,
        max_tokens: usize,
        payload: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            op: A2AOp::Do,
            from: from.into(),
            to: to.into(),
            domain: domain.into(),
            confidence: 1.0,
            max_tokens,
            branch: MAIN_BRANCH.to_string(),
            timestamp_ns: monotonic_now_ns(),
            snapshot_id: None,
            payload: compress_a2a_payload(&payload.into()),
        }
    }

    /// Creates a compact `OK` result message stamped with monotonic 64-bit nanosecond timestamp.
    pub fn reply_ok(
        id: impl Into<String>,
        from: impl Into<String>,
        to: impl Into<String>,
        domain: impl Into<String>,
        confidence: f32,
        payload: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            op: A2AOp::Ok,
            from: from.into(),
            to: to.into(),
            domain: domain.into(),
            confidence: confidence.clamp(0.0, 1.0),
            max_tokens: 0,
            branch: MAIN_BRANCH.to_string(),
            timestamp_ns: monotonic_now_ns(),
            snapshot_id: None,
            payload: compress_a2a_payload(&payload.into()),
        }
    }

    /// Creates a branch-coordination `@A2A` message (`BR`, `SNAP`, or `MRG`).
    pub fn branch_op(
        id: impl Into<String>,
        op: A2AOp,
        from: impl Into<String>,
        to: impl Into<String>,
        branch: impl Into<String>,
        snapshot_id: Option<i64>,
        payload: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            op,
            from: from.into(),
            to: to.into(),
            domain: "iceberg".to_string(),
            confidence: 1.0,
            max_tokens: 0,
            branch: normalize_branch_name(&branch.into()),
            timestamp_ns: monotonic_now_ns(),
            snapshot_id,
            payload: compress_a2a_payload(&payload.into()),
        }
    }

    /// Creates a `DATA` `@A2A` message transporting Apache Arrow `RecordBatch`es using
    /// [`crate::table::AdaptiveArrowIpc`] (auto-choosing uncompressed, `LZ4_FRAME`, `ZSTD`, or
    /// zero-copy `DramPool` `URI` handle based on table size & column types!).
    pub async fn data_arrow_batches(
        id: impl Into<String>,
        from: impl Into<String>,
        to: impl Into<String>,
        domain: impl Into<String>,
        batches: &[arrow_array::RecordBatch],
        wire_opts: &crate::table::ArrowIpcWireOptions,
    ) -> Result<Self> {
        let payload = crate::table::AdaptiveArrowIpc::encode_a2a_wire_payload(batches, wire_opts).await?;
        Ok(Self {
            id: id.into(),
            op: A2AOp::Data,
            from: from.into(),
            to: to.into(),
            domain: domain.into(),
            confidence: 1.0,
            max_tokens: 0,
            branch: MAIN_BRANCH.to_string(),
            timestamp_ns: monotonic_now_ns(),
            snapshot_id: None,
            payload,
        })
    }

    /// Returns `true` if `self.payload` carries an `@ARROW1~...` adaptive Arrow IPC tabular frame.
    pub fn has_arrow_batches(&self) -> bool {
        crate::table::is_arrow_a2a_payload(&self.payload)
    }

    /// Decodes the embedded `@ARROW1~...` adaptive Arrow IPC payload back into `(Vec<RecordBatch>, IpcWireCodec, String)`.
    pub async fn decode_arrow_batches(
        &self,
    ) -> Result<(
        Vec<arrow_array::RecordBatch>,
        crate::table::IpcWireCodec,
        String,
    )> {
        crate::table::AdaptiveArrowIpc::decode_a2a_wire_payload(&self.payload).await
    }

    /// Fluent builder attaching Iceberg `branch` and optional `snapshot_id`.
    pub fn with_branch_lineage(
        mut self,
        branch: impl Into<String>,
        snapshot_id: Option<i64>,
    ) -> Self {
        self.branch = normalize_branch_name(&branch.into());
        self.snapshot_id = snapshot_id;
        self
    }

    /// Encodes into the ultra-compact single-line wire string with inline lineage tags.
    pub fn encode(&self) -> String {
        let escaped = self
            .payload
            .replace('|', "/")
            .replace(['\r', '\n'], " ");
        let b = normalize_branch_name(&self.branch);
        let snap_part = match self.snapshot_id {
            Some(sid) => format!(";s={sid}"),
            None => String::new(),
        };
        format!(
            "@A2A|1|{}|{}>{}|{}|{}|c={:.2}|t={};b={};ts={}{}|{}",
            self.op,
            self.from,
            self.to,
            self.id,
            self.domain,
            self.confidence.clamp(0.0, 1.0),
            self.max_tokens,
            b,
            self.timestamp_ns,
            snap_part,
            escaped.trim()
        )
    }

    /// Decodes a wire string produced by `A2AMessage::encode()` (supports v1 and v2 lineage tags).
    pub fn decode(wire: &str) -> Result<Self> {
        let parts: Vec<&str> = wire.trim().splitn(9, '|').collect();
        if parts.len() < 9 || parts[0] != "@A2A" {
            return Err(Error::Agent(format!("invalid A2A wire frame: '{wire}'")));
        }
        let op = parts[2].parse::<A2AOp>()?;
        let (from, to) = parts[3]
            .split_once('>')
            .ok_or_else(|| Error::Agent(format!("invalid A2A route '{}'", parts[3])))?;
        let id = parts[4].to_string();
        let domain = parts[5].to_string();
        let confidence = parts[6]
            .strip_prefix("c=")
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);

        let mut max_tokens = 0usize;
        let mut branch = MAIN_BRANCH.to_string();
        let mut timestamp_ns = 0i64;
        let mut snapshot_id = None;
        for kv in parts[7].split(';') {
            if let Some(t) = kv.strip_prefix("t=") {
                max_tokens = t.parse::<usize>().unwrap_or(0);
            } else if let Some(b) = kv.strip_prefix("b=") {
                branch = normalize_branch_name(b);
            } else if let Some(ts) = kv.strip_prefix("ts=") {
                timestamp_ns = ts.parse::<i64>().map(normalize_to_nanos).unwrap_or(0);
            } else if let Some(s) = kv.strip_prefix("s=") {
                snapshot_id = s.parse::<i64>().ok();
            }
        }
        if timestamp_ns == 0 {
            timestamp_ns = monotonic_now_ns();
        }
        let payload = parts[8].to_string();

        Ok(Self {
            id,
            op,
            from: from.to_string(),
            to: to.to_string(),
            domain,
            confidence,
            max_tokens,
            branch,
            timestamp_ns,
            snapshot_id,
            payload,
        })
    }

    /// Estimates tokens saved compared to an equivalent verbose human-language inter-agent prompt.
    pub fn estimated_tokens_saved(&self) -> u64 {
        let compact_toks = (self.encode().len() / 4).max(1) as u64;
        let verbose_equiv = ((self.payload.len() / 4) as u64) + 58;
        verbose_equiv.saturating_sub(compact_toks)
    }
}

/// Strips verbose human filler from inter-agent payloads to minimize token count
/// (preserving `@ARROW1~...` binary/URI tabular frames verbatim!).
pub fn compress_a2a_payload(raw: &str) -> String {
    if crate::table::is_arrow_a2a_payload(raw) {
        return raw.trim().to_string();
    }
    let mut s = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    for filler in [
        "Please ",
        "please ",
        "Could you ",
        "could you ",
        "Can you ",
        "can you ",
        "I would like you to ",
        "Thank you for ",
        "thank you",
        "kindly ",
    ] {
        s = s.replace(filler, "");
    }
    s.trim().to_string()
}

/// Category of a centralized reflection / telemetry event streamed across agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReflectionKind {
    FractalRouted,
    PromptOptimized,
    Critique,
    Correction,
    A2ATransfer,
    AgentSpawned,
    Consolidated,
    IcebergBranch,
    SessionSaved,
    CriticalAlert,
}

impl fmt::Display for ReflectionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FractalRouted => write!(f, "route"),
            Self::PromptOptimized => write!(f, "prompt_opt"),
            Self::Critique => write!(f, "critic"),
            Self::Correction => write!(f, "correction"),
            Self::A2ATransfer => write!(f, "a2a"),
            Self::AgentSpawned => write!(f, "spawn"),
            Self::Consolidated => write!(f, "consolidate"),
            Self::IcebergBranch => write!(f, "iceberg"),
            Self::SessionSaved => write!(f, "autosave"),
            Self::CriticalAlert => write!(f, "CRITICAL"),
        }
    }
}

/// Single reflection/event entry streamed into the centralized `ReflectionHub`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReflectionEvent {
    pub timestamp_ms: i64,
    #[serde(default, alias = "timestamp_us")]
    pub timestamp_ns: i64,
    pub agent_id: String,
    pub kind: ReflectionKind,
    pub summary: String,
    pub tokens_saved: u64,
}

/// Centralized, standardized, streaming reflection & statistics hub shared across
/// the root `Agent`, all spawned/replicated child agents, and the interactive `Shell`.
pub struct ReflectionHub {
    tx: broadcast::Sender<ReflectionEvent>,
    ring: RwLock<VecDeque<ReflectionEvent>>,
    max_ring: usize,
    stats: RwLock<SessionStats>,
}

impl Default for ReflectionHub {
    fn default() -> Self {
        Self::new(256)
    }
}

impl ReflectionHub {
    /// Creates a new `ReflectionHub` retaining the latest `max_ring` events.
    pub fn new(max_ring: usize) -> Self {
        let (tx, _) = broadcast::channel(max_ring.max(32));
        Self {
            tx,
            ring: RwLock::new(VecDeque::with_capacity(max_ring.min(512))),
            max_ring: max_ring.max(16),
            stats: RwLock::new(SessionStats::default()),
        }
    }

    /// Publishes an event (with full 64-bit nanosecond UTC timestamp) to all live subscribers
    /// and retains it in the shared ring buffer.
    pub fn emit(
        &self,
        agent_id: impl Into<String>,
        kind: ReflectionKind,
        summary: impl Into<String>,
        tokens_saved: u64,
    ) {
        let ts_ns = monotonic_now_ns();
        let event = ReflectionEvent {
            timestamp_ms: ts_ns / NANOS_PER_MILLI,
            timestamp_ns: ts_ns,
            agent_id: agent_id.into(),
            kind,
            summary: summary.into(),
            tokens_saved,
        };
        if let Ok(mut guard) = self.ring.write() {
            if guard.len() >= self.max_ring {
                guard.pop_front();
            }
            guard.push_back(event.clone());
        }
        if tokens_saved > 0 {
            if let Ok(mut st) = self.stats.write() {
                match kind {
                    ReflectionKind::A2ATransfer => st.record_a2a_savings(tokens_saved),
                    ReflectionKind::PromptOptimized => st.record_prompt_opt_savings(tokens_saved),
                    _ => {}
                }
            }
        }
        let _ = self.tx.send(event);
    }

    /// Subscribes to the live streaming event feed.
    pub fn subscribe(&self) -> broadcast::Receiver<ReflectionEvent> {
        self.tx.subscribe()
    }

    /// Returns the most recent `limit` reflections (oldest-to-newest).
    pub fn recent(&self, limit: usize) -> Vec<ReflectionEvent> {
        let Ok(guard) = self.ring.read() else {
            return Vec::new();
        };
        let n = limit.min(guard.len());
        guard.iter().skip(guard.len() - n).cloned().collect()
    }

    /// Records a completed turn into the centralized shared `SessionStats`.
    pub fn record_turn(
        &self,
        model_id: &str,
        target: crate::engine::ExecutionTarget,
        usage: crate::llm::TokenUsage,
        latency_ms: u64,
        cached: bool,
    ) {
        if let Ok(mut st) = self.stats.write() {
            st.record_turn(model_id, target, usage, latency_ms, cached);
        }
    }

    /// Records a critique/correction event into the centralized stats.
    pub fn record_critique(&self, recorded_correction: bool) {
        if let Ok(mut st) = self.stats.write() {
            st.record_critique(recorded_correction);
        }
    }

    /// Replaces the centralized session stats (e.g., when resuming a persisted session).
    pub fn set_stats(&self, stats: SessionStats) {
        if let Ok(mut st) = self.stats.write() {
            *st = stats;
        }
    }

    /// Returns a snapshot of the centralized shared `SessionStats`.
    pub fn stats(&self) -> SessionStats {
        self.stats.read().map(|g| g.clone()).unwrap_or_default()
    }
}
