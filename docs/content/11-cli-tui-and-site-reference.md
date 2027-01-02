# CLI, Terminal TUI & Web Workbench Reference

The **`yggdryl`** package (`node/cli`) provides three integrated operator interfaces backed by `@yggdryl/wasm` and `yggdryl-daemon`:
1. **31-Command Structured CLI** (`yggdryl <command> [--json] [--no-color]`) organized into 5 domain groups—featuring dedicated **`yggdryl fs`** (filesystem, `< 65 KB` headers, XXH3-64/128 hashing, codecs & ZIP), **`yggdryl table`** (10-format columnar & Excel `.xlsx` I/O + compaction), **URI-native `yggdryl sql`**, and **`yggdryl aws iam|sso|bedrock|s3tables`**.
2. **6-Section Interactive Terminal TUI Workbench** (`yggdryl tui`) with `/fs`, `/table`, `/sql`, `/aws`, `/models --provider aws`, tab-completion, and persistent history.
3. **Interactive Web Workbench & Static GitHub Pages App** (`yggdryl site --open`, `GET /` on `yggdryl serve`, and `yggdryl docs serve --open`) with a live **`☁️ AWS Bedrock & SageMaker`** filter pill and cloud badges.

---

## 1. Key Command Highlights

### `yggdryl fs` — Universal `BaseURI` Filesystem, `< 65 KB` Headers & XXH3

```bash
yggdryl fs ls s3://yggdryl-lake/events/ --recursive
yggdryl fs glob "s3://yggdryl-lake/events/**/*.parquet"
yggdryl fs cat ./report-cp1252.txt --max-bytes 65536
yggdryl fs put s3://yggdryl-lake/config.json --content '{"tier":"hot"}'
yggdryl fs cp ./local/snapshots s3://yggdryl-lake/snapshots --recursive
yggdryl fs mv ./staging.parquet ./ready.parquet
yggdryl fs rm s3://yggdryl-lake/tmp/ --recursive
yggdryl fs stat s3://yggdryl-lake/events/part-0.parquet     # alias: headers (<65 KB budget)
yggdryl fs hash ./model.safetensors --seed 0                # streaming xxh3_64 & xxh3_128
yggdryl fs compress ./events.jsonl ./events.jsonl.zst --codec zstd --level best
yggdryl fs decompress ./events.jsonl.zst ./events.jsonl
yggdryl fs zip pack ./bundle.zip ./dim_users.arrow ./fact_events.jsonl
```

### `yggdryl table` — 10-Format Structured Table I/O & Compaction

```bash
yggdryl table read ./finance.xlsx --sheet Revenue --where "amount > 500" --limit 20  # alias: head
yggdryl table write ./users.parquet --input @users.json --mode merge-by --by id --keep last
yggdryl table convert ./finance.xlsx#Revenue s3://yggdryl-lake/revenue.parquet --mode overwrite
yggdryl table schema ./users.parquet
yggdryl table stats ./users.parquet
yggdryl table compact ./lake/events --chunk-rows 262144
```

### `yggdryl models list --provider` & `yggdryl aws iam|sso|bedrock`

```bash
# Authenticate with AWS SSO (launches browser & captures local OIDC PKCE loopback redirect)
yggdryl aws sso login --start-url https://my-org.awsapps.com/start --sso-region us-east-1

# Preview exact IAM policy diff and prompt [y/N] interactively before applying
yggdryl aws iam ensure-permissions --extra-buckets my-lake-bucket

# List & smoke-test live AWS Bedrock foundation models, inference profiles & SageMaker endpoints
yggdryl aws bedrock models
yggdryl aws bedrock test

# List unified local 3-tier + live discovered AWS Bedrock & SageMaker models
yggdryl models list --provider all
yggdryl models list --provider aws
```

---

## 2. Global Options & Environment Variables

| Option / Variable | Description |
| :--- | :--- |
| `-v, --version` | Print the `yggdryl` semantic version (`0.1.0`) |
| `--json` | Emit deterministic machine-readable JSON envelopes across every command |
| `--no-color` / `NO_COLOR=1` | Disable ANSI terminal colors and Unicode status glyphs |
| `--auto-serve` / `YGGDRYL_AUTO_SERVE=1` | Automatically start background `yggdryl-daemon` if not running |
| `YGGDRYL_DAEMON_URL` | Target a remote or custom `yggdryl-daemon` HTTP control-plane endpoint |
| `YGGDRYL_HOME_CACHE` | Override state, model overrides, daemon state, and CLI history directory |
| `YGGDRYL_WASM_PATH` | Override path to `yggdryl_wasm.wasm` |
| `YGGDRYL_DAEMON_BIN` | Override path to the native `yggdryl-daemon` binary |

---

## 3. Interactive Terminal TUI (`yggdryl tui`) & Web Workbench (`yggdryl site`)

Launch the interactive 6-section terminal workbench by running `yggdryl` with no arguments in a TTY (or `yggdryl tui`):
- **`[1] Chat & Agents`**: Stream live chat tokens or run `/agents`, `/agent <name>`, `/tree`.
- **`[2] Models & Placement`**: Explore local 3-tier residency & live AWS cloud models via `/models --provider aws`, `/recommend`, `/plan <model>`, `/load <model>`.
- **`[3] Engine & Ledger`**: Inspect Committed vs Cache bars ranked by `seconds_saved_per_byte` (`/ledger`, `/flex`, `/goal`).
- **`[4] Data, SQL & Iceberg`**: Execute `/sql <SELECT | MERGE INTO ...>`, `/table read <uri>`, `/fs stat <uri>`, `/iceberg query <uri>`.
- **`[5] AI Memory & DRAM`**: Manage 34-column Arrow memory & DRAM spill pools (`/memory`, `/dram`).
- **`[6] Connections & Cloud`**: Configure coding harnesses & AWS (`/connections`, `/aws iam|sso|bedrock`, `/hf`, `/mcp`).

```bash
# Start the live hybrid Web Workbench (http://127.0.0.1:41118)
yggdryl site --open

# Rebuild static GitHub Pages documentation & pure universal JS WASM playground into ./docs
yggdryl docs build

# Read built-in terminal topic guides (including duckdb-ext, fs, table, aws, mcp)
yggdryl docs show duckdb-ext
```

---

## 4. Complete Auto-Generated CLI Command Reference

> [!NOTE]
> The command tree below is introspected directly from `createProgram()` in `node/cli/src/program.ts` during `yggdryl docs build`, guaranteeing 100% parity with the compiled CLI binary.

<!-- YGGDRYL_LIVE_CLI_REFERENCE -->
