# Yggdryl Rust Implementation Guidelines

This document defines the core development philosophy, workspace layout, domain-owned `Base*` trait hierarchy, shared `Scheme` redirector, symmetric adaptive `BaseURI`/`URI`, `BaseURL`/`URL`, and `BaseURN`/`URN` resource I/O (Disk `Lri`/`Lrl`/`Lrn`, Memory `Mri`/`Mrl`/`Mrn`, HTTP `HttpUri`, AWS `Ari`/`Arn`/`Arl`), live auto-adaptive `Engine`, and testing standards for **Yggdryl**.

---

## 1. Core Development Principles (Simplicity, Reuse & Enhancement First)

Every contribution to **Yggdryl** must follow these foundational rules:

1. **Keep It Simple & Direct**:
   - Prefer crisp, clear names (`BaseEngine` + `Engine`, `BaseLlm` + `Llm`, `BaseAgent` + `Agent`, `BaseURI` + `URI`, `BaseURL` + `URL`, `BaseURN` + `URN`, `Scheme`) over verbose, over-engineered wrappers.
   - Avoid artificial dumping-ground modules (e.g., no standalone `traits/` folder detached from its domain). Every domain owns its `Base*` trait, enums, and concrete implementations cohesively.
2. **Reuse & Enhance Shared Core Implementations First**:
   - Before writing any new utility, parser, signer, cache, or storage helper, **check existing core abstractions and enhance them in place** rather than creating isolated one-off implementations.
   - Examples:
     - All disk paths, RAM keys, HTTP/WS URLs, HuggingFace locators, URNs, and AWS ARNs/ARLs MUST go through `uri::{Scheme, BaseURI, URI, BaseURL, URL, BaseURN, URN, Lri, Lrl, Lrn, Mri, Mrl, Mrn, HttpUri, RfcUrn}` and `aws::{Ari, Arn, Arl}` — never hand-concatenate URLs or write ad-hoc path normalization in feature modules.
     - All multi-alias scheme dispatch (`file`/`local`/`fs`, `mem`/`ram`/`memory`, `s3`/`s3a`/`s3n`, `hf`/`huggingface`) MUST reuse `uri::Scheme`.
     - All disk caching MUST reuse `cache::{BaseCache, DiskCache}` keyed directly by `CacheKey = URI`.
     - All AWS request signing MUST reuse `aws::AwsSigV4::sign_uri(&dyn BaseURI)`.
   - Push reusable capabilities downward into the core `yggdryl` library crate so `yggdryl-cli` and all external consumers leverage a single shared source of truth.
3. **Cross-Platform Transparency**:
   - Local Disk URIs (`Lrl`, `Lrn`, `Lri`) MUST normalize Windows drive paths (`C:\...`), UNC paths (`\\server\share\...`), `file://localhost/...`, `local://`, `fs://`, percent-encoded URLs (`%20`, `%3A`, UTF-8), dot-segments (`.`/`..`), and POSIX paths (`/var/...`) into the **same canonical values** across Windows, Linux, and macOS.
4. **Live Auto-Adaptive Execution**:
   - Never hard-segregate local vs remote cloud execution into rigid static modes when dynamic live adaptation is possible. `Engine` maintains a live pool of `BaseEngine` backends and continuously scores, swaps, caches, and recovers per request.
5. **Clean Modularity Only Where Cohesive**:
   - Group external ecosystems into dedicated modules (`hf/`, `aws/`) and split into submodules only when files grow large or separate distinct responsibilities.

---

## 2. Workspace Layout

```text
/
├── .github/workflows/release.yml  # Automatic version-checked cross-platform CLI releases
├── IMPLEMENTATION_GUIDELINES.md
├── README.md
└── rust/
    ├── Cargo.toml                 # Workspace root + core `yggdryl` library crate
    ├── src/
    │   ├── lib.rs                 # Public API facade, `Runtime`, and `prelude`
    │   ├── error.rs               # Unified `Error` enum & `Result<T>`
    │   ├── config.rs              # `Config`, `CacheConfig`, `SchedulerConfig`, `OptimizationGoal`
    │   ├── uri/                   # Shared `Scheme` + `BaseURI`/`URI`, `BaseURL`/`URL`, `BaseURN`/`URN`
    │   │   ├── mod.rs             # `BaseURI` (getters/setters/with_*/path ops/hashing/create/delete/mmap/streaming/interop), `URI`, `RawUri`, `Authority`
    │   │   ├── ops.rs             # Generic path ops, trailing-slash & dedup normalization, filename/ext ops, URI merge/resolve, SHA-256/FNV-1a hashing
    │   │   ├── scheme.rs          # `Scheme` multi-alias registry & central URI/URL/URN redirector
    │   │   ├── stream.rs          # `ByteStream`, `StreamBatchConfig`, zero-copy `MappedBytes` (`mmap`/RAM/`Bytes`)
    │   │   ├── local.rs           # Dedicated Disk `Lri`, `Lrl`, `Lrn` (`file://`, `local://`, `fs://`, OS paths)
    │   │   ├── mem.rs             # Dedicated RAM `Mri`, `Mrl`, `Mrn`, `RamStore` (`mem://`, `ram://`, `memory://`, `mrn:`)
    │   │   ├── http.rs            # Full `HttpUri` (`http://`, `https://`, `ws://`, `wss://`, `hf://`, `huggingface://`)
    │   │   ├── url.rs             # `BaseURL`, `URL` (`Lrl | Mrl | Arl | Http`)
    │   │   └── urn.rs             # `BaseURN`, `URN` (`Lrn | Mrn | Arn | Rfc`), `RfcUrn`
    │   ├── memory/                # Scalable tiered DRAM + Apache Arrow IPC AI memory
    │   │   ├── mod.rs             # `.cache/yggdryl/{ai,dram,agents}`, `ContextCategory`, `classify_context`, embeddings
    │   │   ├── dram.rs            # `DramPool` (GPU/RAM/CPU/Disk auto-spilling, mmap, dedicated GC)
    │   │   └── arrow_store.rs     # `ArrowMemoryStore` (URI-backed Arrow IPC caching, copy_to_uri, similarity recall, async auto-compaction)
    │   ├── aws/                   # Dedicated AWS provider module
    │   │   ├── mod.rs
    │   │   ├── uri.rs             # `Ari`, `Arn`, `Arl` (AWS identifiers + SigV4 streaming byte I/O)
    │   │   ├── config.rs          # `AwsConfig`, `AwsBackend`
    │   │   ├── sigv4.rs           # `AwsSigV4` pure-Rust signer (`sign_uri(&dyn BaseURI)`)
    │   │   ├── source.rs          # `AwsSource` (S3 cached artifacts + Bedrock/SageMaker)
    │   │   └── engine.rs          # `AwsEngine` (Bedrock Converse + SageMaker Runtime)
    │   ├── hf/                    # Dedicated HuggingFace provider module
    │   │   ├── mod.rs
    │   │   ├── config.rs          # `HfConfig`
    │   │   └── source.rs          # `HfSource`
    │   ├── hardware/              # `BaseHardwareProbe`, `SystemProbe`, `StaticProbe`, live `Scheduler`
    │   ├── cache/                 # `BaseCache`, `CacheKey = URI`, `DiskCache`, `ResponseCache`
    │   ├── source/                # `BaseSource`, `SourceKind`, `SourceRouter`
    │   ├── model/                 # Pure binary source `BaseModel`, `ModelSpec`, `ModelLocation`, `Model` (raw or rewritten), `ModelPresets`, `ModelRegistry`
    │   ├── llm/                   # `BaseLlm`, chat/generation types, `format_prompt`, `Llm`, `SessionStats` & `ModelPricing` (`stats.rs`)
    │   ├── engine/                # `BaseEngine`, `LocalEngine` (Candle), `AwsEngine`, live adaptive `Engine`
    │   └── agent/                 # Unified URI-addressed recursive `Agent` middleware (`agent.rs`, `manager.rs`, `critic.rs`, `protocol.rs`, `moe.rs`, `self_improve.rs`, `tools.rs`)
    ├── tests/                     # Isolated core tests per domain + unified agent tests + live light-model E2E test
    └── cli/                       # Isolated CLI crate (`yggdryl-cli` -> `yggdryl` binary)
        ├── Cargo.toml
        ├── src/
        │   ├── lib.rs
        │   ├── cli.rs
        │   ├── commands.rs
        │   ├── helper.rs          # Interactive Tab completion, inline ghost hints, highlighting & multi-line validation
        │   ├── style.rs           # Zero-dependency ANSI `Theme`, progress bars & TTY `Spinner`
        │   ├── shell.rs           # Unified Agent-first shell (`/agents`, `/agent`, `/auto`, `/stats`, `/reflections`, `/consolidate`, `/benchmark`)
        │   └── main.rs
        └── tests/
            └── shell_tests.rs
```

---

## 3. Testing & Release Standards

- **Isolated Domain Tests**: Every domain in `/rust/src/` has an isolated integration test file in `/rust/tests/` (and `/rust/cli/tests/` for the CLI).
- **Live Light-Model Verification**: `tests/light_model_e2e_tests.rs` runs a real lightweight HuggingFace GGUF model (`smollm2-135m-q4`) end-to-end through `HfSource -> DiskCache -> LocalEngine -> Engine -> Llm -> Agent`.
- **Automated Releases**: Bumping `version` in `rust/Cargo.toml` on `main` automatically triggers `.github/workflows/release.yml` to build and publish `yggdryl` CLI binaries for macOS, Linux, and Windows.
