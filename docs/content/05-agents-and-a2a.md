# Managed RFC 9562 UUIDv7 Agents & Recursive `@A2A` Hierarchy

Every agent in Yggdryl is a first-class, URI-addressed (`agent://<name-or-uuidv7>`), stateful entity identified by a time-ordered **RFC 9562 UUIDv7** and backed by a **34-column Apache Arrow IPC + Apache Iceberg v3 episodic & semantic memory store**.

---

## 1. Agent Addressing & Lifecycle

Agents can be referenced interchangeably across the CLI, HTTP `/v1`, MCP `/mcp`, and `@A2A` wire messages by:
1. **Human Name**: `architect`, `sql-specialist`
2. **Short Index**: `#1`, `#2`
3. **Canonical URI**: `agent://architect` or `agent://01941f2a-7c00-7000-8000-000000000001`
4. **RFC 9562 UUIDv7**: `01941f2a-7c00-7000-8000-000000000001` (encodes millisecond creation timestamp in the upper 48 bits for natural chronological sorting)

```bash
# Create a root coordinator agent
yggdryl agents create --name "lead-architect" --role "Distributed Data & AI Architect" --model yggdryl-local-q4

# Fork an existing agent (zero-copy snapshot of configuration & memory pointers)
yggdryl agents fork lead-architect --name "lead-architect-exp"

# Switch execution mode between Autonomous (auto-delegates & self-critiques) and Guided
yggdryl agents mode lead-architect autonomous

# Tune generation & critic thresholds
yggdryl agents tune lead-architect --temperature 0.2 --max-tokens 4096
```

---

## 2. Recursive `@A2A` Specialist Hierarchy & `MoeRouter`

Unlike flat multi-agent chat rooms, Yggdryl organizes agents into a **recursive tree of domain specialists** connected via the `@A2A` (Agent-to-Agent) protocol (`@A2AFrame` with nanosecond timestamps, causal parent trace IDs, and budget ceilings):

```mermaid
flowchart TD
  Root["lead-architect (Root Coordinator)"] --> Coding["coding (Software & Systems Engineering)"]
  Coding --> RustURI["rust_uri (Yggdryl URI / URL / URN / ARN & Storage I/O)"]
  Coding --> SqlIce["sql-specialist (DuckDB 2.0 SQL & Iceberg v3)"]
  Root --> Reasoning["reasoning (Architecture & Planning)"]
  Reasoning --> MultiAgent["multi_agent (@A2A Orchestration)"]
  Root --> SysOps["sysops (Systems, Hardware & Cloud)"]
  SysOps --> AwsCloud["aws_cloud (AWS SigV4, S3, Bedrock & Glue)"]
```

### How `MoeRouter` Selects Specialists

When a task arrives at a parent agent:
1. **`MoeRouter`** scores the prompt against each child specialist's domain embedding, capability tags, and historical rolling quality score (`q`, updated via exponential moving average from `SelfCritic` evaluations).
2. You can preview routing deterministically without running generation via `yggdryl agents route`:

```bash
# Add a nested child specialist under lead-architect
yggdryl agents child create lead-architect --name "iceberg-specialist" --role "Apache Iceberg v3 & Partition Pruning"

# Render the full recursive @A2A agent tree
yggdryl agents tree

# Preview which specialist MoeRouter selects and its confidence score
yggdryl agents route lead-architect "Compact Iceberg v3 manifests and emit roaring deletion vectors"

# Explicitly delegate a sub-task to a named specialist
yggdryl agents delegate lead-architect --to iceberg-specialist "Generate partition spec for hourly events"
```

---

## 3. `SelfCritic`, 34-Column Arrow AI Memory & Memory-to-GGUF Consolidation

1. **`SelfCritic`**: Evaluates candidate responses across correctness, completeness, constraint adherence, and tool accuracy. If a response scores below the configured quality threshold in `Autonomous` mode, the agent refines its output automatically and updates the specialist's `MoeRouter` quality prior.
2. **34-Column `ArrowMemoryStore`**: Stores episodic turns, tool invocations, semantic embeddings, tags, importance scores, and `created_at_ns` / `last_accessed_ns` 64-bit nanosecond UTC timestamps with hourly partition pruning:
   ```bash
   yggdryl ai-memory remember "Always drop MappedBytes before atomic file replacement on Windows" --tags "windows,mmap,io"
   yggdryl ai-memory recall "Windows atomic file replacement"
   yggdryl ai-memory stats
   yggdryl ai-memory compact
   ```
3. **Memory Consolidation (`consolidate`)**: Distills high-value episodic memories from an agent's Arrow/Iceberg store into persistent model adapter/GGUF weights via `SelfImprover`.
