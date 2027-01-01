# Yggdryl

**Yggdryl** is a pure-Rust, autonomous, live auto-adaptive AI framework with an isolated Claude-CLI-like interactive agent shell. It unifies local quantized LLM inference (`hf` + Candle + `DiskCache`) with remote AWS cloud capacity extension (`aws`) behind cohesive domain-owned `Base*` traits, a live dynamically swapping `Engine`, and an adaptive `BaseURI` / `URI` resource I/O layer (`Lri`/`Lrl`/`Lrn` for local Disk & RAM, `Ari`/`Arn`/`Arl` for AWS).

See [IMPLEMENTATION_GUIDELINES.md](IMPLEMENTATION_GUIDELINES.md) for full architecture and guidelines.

---

## Architecture Highlights

- **Workspace Separation**:
  - Core library (`yggdryl` in `/rust/src` & `/rust/tests`) — pure library with zero CLI dependencies.
  - Isolated CLI crate (`yggdryl-cli` in `/rust/cli`, binary `yggdryl`) — Claude-CLI-like interactive `Shell` and CLI subcommands.
- **Symmetric Adaptive `Scheme`, `BaseURI`/`URI`, `BaseURL`/`URL`, `BaseURN`/`URN` (`src/uri/` & `src/aws/uri.rs`)**:
  - Shared `Scheme` enum supporting multi-alias dispatch (`file`/`local`/`fs`, `mem`/`ram`/`memory`, `s3`/`s3a`/`s3n`, `hf`/`huggingface`, `http`/`https`/`ws`/`wss`) with unified getters, setters, generic `with_*` builders, `Clone`/`clone_box`, full `URI`/`URL`/`URN` interop, and async `read_bytes`/`write_bytes`/`exists`/`delete`:
    - **Disk (`src/uri/local.rs`)**: Dedicated `Lri` (`Lrl` + `Lrn`) with cross-platform Windows/Linux/UNC/encoded-URL path normalization and atomic disk I/O.
    - **Memory (`src/uri/mem.rs`)**: Dedicated `Mri` (`Mrl` + `Mrn`) backed by thread-safe zero-copy `RamStore` (`mem://`, `ram://`, `memory://`, `mrn:`).
    - **HTTP / WebSocket / HF (`src/uri/http.rs`)**: Full `HttpUri` with default-port normalization, TLS/WS transforms, HTTP verbs (`GET`/`PUT`/`POST`/`HEAD`/`DELETE`), and HuggingFace Hub builders.
    - **AWS (`src/aws/uri.rs`)**: `Ari` (`Arn` + `Arl`) for `arn:aws:...`, `s3`/`s3a`/`s3n://...`, Bedrock, and SageMaker with SigV4-authenticated byte I/O.
  - `CacheKey = URI` — every local, memory, HF, HTTP, or AWS identifier works directly as a `DiskCache` key.
- **Live Auto-Adaptive `Engine` (`src/engine/` & `src/hardware/`)**:
  - Manages a dynamic pool of backends (`LocalEngine`, `AwsEngine`, custom `BaseEngine`s) with live hardware RAM/CPU profiling, warm-model bonuses, rolling EMA latency & tok/s tracking, and circuit-breaker cooldowns — swapping freely across local and cloud compute without rigid local/remote modes.
- **Dedicated Provider Modules**:
  - `src/hf/` — HuggingFace Hub config (`HfConfig`) and cached source (`HfSource`).
  - `src/aws/` — AWS URI (`Ari`/`Arn`/`Arl`), config (`AwsConfig`), pure-Rust `AwsSigV4`, `AwsSource`, and `AwsEngine`.
- **Generic Streaming, Zero-Copy `mmap`, Tiered DRAM & Apache Arrow IPC Memory (`src/uri/stream.rs`, `src/memory/`)**:
  - `BaseURI::{read_mmap, read_stream, write_stream}` with `StreamBatchConfig` (OS `mmap` on Disk, zero-copy `Arc<Vec<u8>>` in RAM, chunked HTTP/S3 streams).
  - `DramPool` (`.cache/yggdryl/dram`): Live GPU/RAM/CPU/Disk auto-spilling memory pool with zero-copy `mmap` reads, hot promotion, and a dedicated Garbage Collector.
  - `ArrowMemoryStore` (`.cache/yggdryl/ai`): Apache Arrow IPC columnar cache & categorized context memory with semantic classification, similarity recall, and async auto-compaction.
- **Mixture of Experts & Model Self-Improvement (`src/agent/moe.rs`, `src/agent/self_improve.rs`)**:
  - `MoeRouter` categorizes prompts, selects optimal models/experts, warms categorized memories in `DramPool`, and tracks live per-expert telemetry.
  - `SelfImprover` refines & shrinks real GGUF/vector weights (outlier clipping, magnitude pruning, Q4/Q8 block quantization) into Arrow IPC artifacts stored at any `URL` (local `.cache/yggdryl/ai/models` first, seamlessly stream-exportable to AWS `s3://...`).
- **Automated Cross-Platform Releases**:
  - `.github/workflows/release.yml` monitors `version` in `rust/Cargo.toml` on `main` and automatically publishes GitHub Releases with prebuilt `yggdryl` binaries for Linux, macOS, and Windows.

---

## Quick Start

```bash
cd rust

# Build the release CLI binary
cargo build -p yggdryl-cli --release

# Launch the interactive Claude-CLI-like agent shell (defaults to lightweight smollm2-135m-q4)
cargo run -p yggdryl-cli --release

# Ask a single-shot question locally (streams tokens live)
cargo run -p yggdryl-cli --release -- ask "What is Rust in one sentence?" --max-tokens 64

# Inspect host hardware profile & compute tier
cargo run -p yggdryl-cli --release -- hardware

# List registered local (hf) & remote (aws) models
cargo run -p yggdryl-cli --release -- models

# Inspect any URI / LRI / LRL / LRN / ARI / ARN / ARL / local path
cargo run -p yggdryl-cli --release -- inspect-id "mem://kv/session1"
cargo run -p yggdryl-cli --release -- inspect-id "arn:aws:bedrock:us-east-1::foundation-model/anthropic.claude-3-5-haiku-20241022-v1:0"

# Pre-download & cache a model locally
cargo run -p yggdryl-cli --release -- pull smollm2-135m-q4

# Run the entire workspace test suite (isolated domain tests + real SmolLM2-135M E2E test)
cargo test --workspace --release
```

### Optional AWS Cloud Capacity Extension

```bash
export AWS_ACCESS_KEY_ID="..."
export AWS_SECRET_ACCESS_KEY="..."
export AWS_REGION="us-east-1"
```

---

## License

Licensed under the [Apache License 2.0](LICENSE).