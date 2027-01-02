//! Hardware-Tuned DuckDB 2.0 SQL Execution Engine (`YggdrylDuckDb`):
//! - Zero-config auto-tuning of `threads`, `memory_limit`, and disk spill `temp_directory`
//!   (`.cache/yggdryl/dram/duckdb_tmp`) from live [`AdaptiveComputeBudget`] telemetry.
//! - Pre-registers the full [`YggdrylDuckDbExtension`] (`yggdryl_scan`, `yggdryl_iceberg`,
//!   `yggdryl_ls`, `yggdryl_glob`, `yggdryl_arrow`, and vectorized Arrow UDFs).
//! - Transparently rewrites Yggdryl URI table literals (`FROM 'bundle.zip#sales.csv.gz'`,
//!   `JOIN 'mem://ns/users'`, `FROM 'iceberg://main/memory'`, `FROM 'data.avro'`) into `yggdryl_scan('...')`!
//! - Supports zero-copy in-memory `&[RecordBatch]` SQL execution via [`ArrowBatchRegistration`]
//!   and enriches output `RecordBatch`es with Yggdryl's Arrow `Schema` & `Field` statistics metadata!

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use arrow_array::RecordBatch;
use arrow_select::concat::concat_batches;
use duckdb::Connection;
use duckdb::vtab::arrow::ArrowBatchRegistration;
use futures_util::stream;

use crate::duckdb_ext::{prepare_batch_for_duckdb, register_yggdryl_extension};
use crate::error::{Error, Result};
use crate::expr::{Expression, StreamStatsCollector};
use crate::memory::{RecordBatchStream, yggdryl_dram_dir};
use crate::table::parallel::AdaptiveComputeBudget;
use crate::table::schema_ops::{upgrade_batch_timestamps_to_ns, upgrade_schema_timestamps_to_ns};

/// Configuration for [`YggdrylDuckDb`], auto-derived from host CPU/RAM/disk probe by default.
#[derive(Debug, Clone)]
pub struct DuckDbEngineConfig {
    /// Worker threads for DuckDB parallel pipeline execution.
    pub threads: usize,
    /// Maximum RAM budget in bytes before DuckDB spills intermediate hash/sort states to `temp_dir`.
    pub memory_limit_bytes: u64,
    /// Out-of-core spill directory (default: `.cache/yggdryl/dram/duckdb_tmp`).
    pub temp_dir: PathBuf,
    /// Maximum disk budget in bytes allowed inside `temp_dir` for out-of-core hash joins, aggregations, and sorts (default: 64 GiB).
    pub max_temp_directory_size_bytes: u64,
    /// Whether DuckDB preserves input scan insertion order (`false` enables higher parallel throughput & lower memory pressure on unordered pipelines).
    pub preserve_insertion_order: bool,
    /// Collect per-column min/max/null & row/batch statistics into output Arrow `Schema`/`Field` metadata.
    pub collect_arrow_stats: bool,
}

impl Default for DuckDbEngineConfig {
    fn default() -> Self {
        let budget = AdaptiveComputeBudget::probe_live();
        Self {
            threads: budget.cpu_parallelism,
            memory_limit_bytes: budget.duckdb_memory_limit_bytes,
            temp_dir: yggdryl_dram_dir().join("duckdb_tmp"),
            max_temp_directory_size_bytes: 64 * 1024 * 1024 * 1024,
            preserve_insertion_order: true,
            collect_arrow_stats: true,
        }
    }
}

/// Hardware-tuned DuckDB 2.0 analytical SQL engine pre-loaded with the `yggdryl` extension.
pub struct YggdrylDuckDb {
    conn: Mutex<Connection>,
    config: DuckDbEngineConfig,
}

impl YggdrylDuckDb {
    /// Returns a process-wide shared warm [`YggdrylDuckDb`] instance with the `yggdryl` extension
    /// pre-registered so stateless SQL queries run in single-digit milliseconds!
    pub fn global() -> Result<&'static Self> {
        static GLOBAL_DUCKDB: OnceLock<YggdrylDuckDb> = OnceLock::new();
        if let Some(db) = GLOBAL_DUCKDB.get() {
            return Ok(db);
        }
        let db = Self::open_auto()?;
        let _ = GLOBAL_DUCKDB.set(db);
        GLOBAL_DUCKDB
            .get()
            .ok_or_else(|| Error::Engine("failed to initialize global YggdrylDuckDb".to_string()))
    }

    /// Opens an in-memory DuckDB 2.0 database pre-configured with hardware-adaptive thread count,
    /// memory budget, out-of-core disk spill directory, and the full `yggdryl` extension!
    pub fn open_auto() -> Result<Self> {
        Self::open_with_config(DuckDbEngineConfig::default())
    }

    /// Opens an in-memory DuckDB 2.0 database with explicit [`DuckDbEngineConfig`].
    pub fn open_with_config(config: DuckDbEngineConfig) -> Result<Self> {
        let _ = std::fs::create_dir_all(&config.temp_dir);
        let conn = Connection::open_in_memory()?;
        Self::configure_connection(&conn, &config)?;
        register_yggdryl_extension(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            config,
        })
    }

    /// Opens a persistent DuckDB `.duckdb` database file on disk pre-loaded with the `yggdryl` extension.
    pub fn open_file(db_path: impl AsRef<std::path::Path>, config: DuckDbEngineConfig) -> Result<Self> {
        let _ = std::fs::create_dir_all(&config.temp_dir);
        if let Some(parent) = db_path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let conn = Connection::open(db_path)?;
        Self::configure_connection(&conn, &config)?;
        register_yggdryl_extension(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            config,
        })
    }

    fn configure_connection(conn: &Connection, cfg: &DuckDbEngineConfig) -> Result<()> {
        let threads = cfg.threads.max(1);
        let mem_mb = (cfg.memory_limit_bytes / (1024 * 1024)).max(16);
        let max_tmp_mb = (cfg.max_temp_directory_size_bytes / (1024 * 1024)).max(256);
        let preserve_order = if cfg.preserve_insertion_order {
            "true"
        } else {
            "false"
        };
        let escaped_tmp = cfg
            .temp_dir
            .to_string_lossy()
            .replace('\\', "/")
            .replace('\'', "''");
        let setup_sql = format!(
            "SET threads = {threads}; \
             SET memory_limit = '{mem_mb}MB'; \
             SET temp_directory = '{escaped_tmp}'; \
             SET max_temp_directory_size = '{max_tmp_mb}MB'; \
             SET preserve_insertion_order = {preserve_order};"
        );
        conn.execute_batch(&setup_sql)?;
        Ok(())
    }

    pub fn config(&self) -> &DuckDbEngineConfig {
        &self.config
    }

    /// Executes any DuckDB 2.0 SQL statement (`CREATE TABLE`, `ATTACH`, `PRAGMA`, `COPY`, etc.) without returning rows.
    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        let rewritten = rewrite_yggdryl_sql_uris(sql);
        let guard = self
            .conn
            .lock()
            .map_err(|_| Error::Engine("YggdrylDuckDb mutex poisoned".to_string()))?;
        guard.execute_batch(&rewritten)?;
        Ok(())
    }

    /// Executes any DuckDB 2.0 SQL query (transparently rewriting Yggdryl URI table literals like
    /// `FROM 'warehouse.zip#sales.csv.gz'` or `JOIN 'mem://ns/tbl'` to `yggdryl_scan('...')`)
    /// and returns canonical 64-bit nanosecond Arrow `RecordBatch`es!
    pub fn query_batches(&self, sql: &str) -> Result<Vec<RecordBatch>> {
        self.query_with_registered_batches(sql, &[])
    }

    /// Bounded-memory streaming Arrow `RecordBatchStream` execution over a cloned [`duckdb::Connection`]
    /// sharing the exact same DuckDB database catalog, spill directory, and registered `yggdryl` extension.
    ///
    /// - Validates and prepares `sql` eagerly before returning `Ok(stream)` so SQL syntax/bind errors surface immediately.
    /// - Streams output `RecordBatch` chunks lazily through a bounded backpressured `mpsc::channel(8)`
    ///   (`O(chunk)` peak RAM even on multi-million-row joins, aggregations, and sorts!).
    /// - Terminates upstream DuckDB chunk fetches immediately if the consumer drops the stream early (`LIMIT`).
    pub fn query_stream(&self, sql: &str) -> Result<RecordBatchStream> {
        let rewritten = rewrite_yggdryl_sql_uris(sql);
        let raw_sql = sql.trim().to_string();
        let collect_stats = self.config.collect_arrow_stats;

        let stream_conn = {
            let guard = self
                .conn
                .lock()
                .map_err(|_| Error::Engine("YggdrylDuckDb mutex poisoned".to_string()))?;
            guard.try_clone()?
        };

        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let (batch_tx, batch_rx) = tokio::sync::mpsc::channel::<Result<RecordBatch>>(8);

        std::thread::Builder::new()
            .name("yggdryl-duckdb-stream".to_string())
            .spawn(move || {
                let mut stmt = match stream_conn.prepare(&rewritten) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = init_tx.send(Err(Error::from(e)));
                        return;
                    }
                };
                // Use `stream_arrow` when column metadata is already resolved or `query_arrow` (chunked Arrow iterator).
                let arrow_iter = match stmt.query_arrow([]) {
                    Ok(it) => it,
                    Err(e) => {
                        let _ = init_tx.send(Err(Error::from(e)));
                        return;
                    }
                };
                let result_schema = upgrade_schema_timestamps_to_ns(arrow_iter.get_schema().as_ref());
                if init_tx.send(Ok(())).is_err() {
                    return;
                }

                let mut collector_opt: Option<StreamStatsCollector> = if collect_stats
                    && !result_schema.fields().is_empty()
                {
                    let ncols = result_schema.fields().len();
                    let fsources: Vec<Option<String>> = result_schema
                        .fields()
                        .iter()
                        .map(|f| Some(f.name().clone()))
                        .collect();
                    let mut extra = HashMap::new();
                    extra.insert("yggdryl.engine".to_string(), "duckdb_v2".to_string());
                    extra.insert("yggdryl.sql.raw".to_string(), raw_sql);
                    Some(StreamStatsCollector::new(
                        &Expression::Wildcard,
                        ncols,
                        fsources,
                        extra,
                    ))
                } else {
                    None
                };

                let mut emitted_any = false;
                for rb in arrow_iter {
                    if rb.num_rows() == 0 {
                        continue;
                    }
                    let upgraded = match upgrade_batch_timestamps_to_ns(&rb) {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = batch_tx.blocking_send(Err(e));
                            return;
                        }
                    };
                    let final_batch = if let Some(ref mut col) = collector_opt {
                        match col.observe_and_annotate(upgraded) {
                            Ok(b) => b,
                            Err(e) => {
                                let _ = batch_tx.blocking_send(Err(e));
                                return;
                            }
                        }
                    } else {
                        upgraded
                    };
                    emitted_any = true;
                    if batch_tx.blocking_send(Ok(final_batch)).is_err() {
                        return;
                    }
                }

                if !emitted_any && !result_schema.fields().is_empty() {
                    let _ = batch_tx
                        .blocking_send(Ok(RecordBatch::new_empty(Arc::new(result_schema))));
                }
            })
            .map_err(|e| Error::Engine(format!("failed to spawn DuckDB stream worker: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(Error::Engine(
                    "DuckDB stream worker exited before query initialization".to_string(),
                ));
            }
        }

        let out_stream = stream::unfold(batch_rx, |mut rx| async move {
            let next_item = rx.recv().await?;
            Some((next_item, rx))
        });
        Ok(Box::pin(out_stream))
    }

    /// End-to-end bounded-memory pipeline executing `sql` in DuckDB 2.0 (with parallel out-of-core
    /// spilling for joins/aggregations/sorts) and streaming resulting `RecordBatch` chunks directly
    /// into `dest` (`Table::write_arrow_stream`) without buffering the full result set in RAM!
    pub async fn stream_sql_to_table(
        &self,
        sql: &str,
        dest: &crate::table::Table,
        options: &crate::table::TableWriteOptions,
    ) -> Result<crate::table::TableWriteReport> {
        use crate::table::BaseTable;
        let result_stream = self.query_stream(sql)?;
        dest.write_arrow_stream(result_stream, options).await
    }

    /// Registers one or more named Arrow `RecordBatch` tables zero-copy via [`ArrowBatchRegistration`]
    /// (e.g. `&[("tbl", &batches)]` or `&[("orders", &orders), ("users", &users)]`), executes full
    /// DuckDB 2.0 SQL (`JOIN`, `WINDOW`, `CTE`, `PIVOT`, `QUALIFY`, ...), and cleans up temp views!
    pub fn query_with_registered_batches(
        &self,
        sql: &str,
        named_tables: &[(&str, &[RecordBatch])],
    ) -> Result<Vec<RecordBatch>> {
        let rewritten = rewrite_yggdryl_sql_uris(sql);
        let guard = self
            .conn
            .lock()
            .map_err(|_| Error::Engine("YggdrylDuckDb mutex poisoned".to_string()))?;

        // Keep `ArrowBatchRegistration` tokens alive for the entire duration of the query!
        let mut registrations: Vec<ArrowBatchRegistration> = Vec::with_capacity(named_tables.len());
        let mut created_views: Vec<String> = Vec::with_capacity(named_tables.len());

        for &(table_name, batches) in named_tables {
            if batches.is_empty() {
                continue;
            }
            let safe_ident = sanitize_sql_identifier(table_name);
            let merged = if batches.len() == 1 {
                prepare_batch_for_duckdb(&batches[0])?
            } else {
                let sch = batches[0].schema();
                let cat = concat_batches(&sch, batches)
                    .map_err(|e| Error::Engine(format!("DuckDB input concat failed: {e}")))?;
                prepare_batch_for_duckdb(&cat)?
            };

            let reg = ArrowBatchRegistration::new(merged);
            // Extract opaque u64 token via `duckdb::ToSql` to create a zero-copy temporary view!
            let token_val = match duckdb::ToSql::to_sql(&(&reg))? {
                duckdb::types::ToSqlOutput::Owned(duckdb::types::Value::UBigInt(t)) => t,
                other => {
                    return Err(Error::Engine(format!(
                        "unexpected ArrowBatchRegistration token output: {other:?}"
                    )));
                }
            };
            let view_sql = format!(
                "CREATE OR REPLACE TEMP VIEW \"{safe_ident}\" AS SELECT * FROM yggdryl_arrow({token_val}::UBIGINT);"
            );
            guard.execute_batch(&view_sql)?;
            created_views.push(safe_ident);
            registrations.push(reg);
        }

        let query_res: Result<Vec<RecordBatch>> = (|| {
            let mut stmt = guard.prepare(&rewritten)?;
            let arrow_iter = stmt.query_arrow([])?;
            let result_schema = upgrade_schema_timestamps_to_ns(arrow_iter.get_schema().as_ref());
            let mut raw_out = Vec::new();
            for rb in arrow_iter {
                if rb.num_rows() > 0 {
                    raw_out.push(upgrade_batch_timestamps_to_ns(&rb)?);
                }
            }
            // Preserve the result Arrow Schema even on 0-row queries (`WHERE 1 = 0`) so
            // `ArrowDisplay` renders headers/types and `--out` exports valid 0-row tables!
            if raw_out.is_empty() && !result_schema.fields().is_empty() {
                raw_out.push(RecordBatch::new_empty(Arc::new(result_schema)));
            }
            Ok(raw_out)
        })();

        for v in &created_views {
            let _ = guard.execute_batch(&format!("DROP VIEW IF EXISTS \"{v}\";"));
        }
        drop(registrations);

        let mut out = query_res?;
        let has_rows = out.iter().any(|b| b.num_rows() > 0);
        if self.config.collect_arrow_stats && has_rows {
            let ncols = out[0].num_columns();
            let fsources: Vec<Option<String>> = out[0]
                .schema()
                .fields()
                .iter()
                .map(|f| Some(f.name().clone()))
                .collect();
            let mut extra = HashMap::new();
            extra.insert("yggdryl.engine".to_string(), "duckdb_v2".to_string());
            extra.insert("yggdryl.sql.raw".to_string(), sql.trim().to_string());
            let mut collector = StreamStatsCollector::new(
                &Expression::Wildcard,
                ncols,
                fsources,
                extra,
            );
            let mut annotated = Vec::with_capacity(out.len());
            for b in out {
                annotated.push(collector.observe_and_annotate(b)?);
            }
            out = annotated;
        }

        Ok(out)
    }

    /// Alias for [`Self::query_batches`] returning canonical 64-bit nanosecond Arrow `RecordBatch`es.
    pub fn query_arrow_batches(&self, sql: &str) -> Result<Vec<RecordBatch>> {
        self.query_batches(sql)
    }

    /// Executes any URI-native SQL `SELECT` (rewriting single-quoted `'uri'` and double-quoted `"uri"`
    /// table references across all formats & schemes into `yggdryl_scan('uri')`), `WRITE INTO`,
    /// `INSERT [OVERWRITE] INTO`, `CREATE [OR REPLACE] TABLE ... AS SELECT`, `COPY ... TO`, or
    /// `MERGE INTO` statement end-to-end through [`YggdrylDuckDb`] + [`crate::table::Table`]!
    pub async fn execute_sql_smart(&self, sql: &str) -> Result<crate::expr::SqlDmlOutcome> {
        use crate::expr::{
            BaseExpression, MergeSource, SqlDmlOutcome, apply_merge_into_batches,
            apply_write_into_batches,
        };

        if let Ok(parsed) = Expression::parse_sql(sql) {
            match parsed {
                Expression::WriteInto(w) => {
                    let q_sql = w
                        .raw_query_sql
                        .clone()
                        .unwrap_or_else(|| w.query.to_sql());
                    let batches = self.query_batches(&q_sql)?;
                    return apply_write_into_batches(&w, batches).await;
                }
                Expression::MergeInto(m) => {
                    let source_batches = match &m.source {
                        MergeSource::Uri { uri } => {
                            let scan_sql =
                                format!("SELECT * FROM '{}'", uri.replace('\'', "''"));
                            self.query_batches(&scan_sql)?
                        }
                        MergeSource::Query {
                            query,
                            raw_query_sql,
                        } => {
                            let q_sql = raw_query_sql
                                .clone()
                                .unwrap_or_else(|| query.to_sql());
                            self.query_batches(&q_sql)?
                        }
                    };
                    return apply_merge_into_batches(&m, source_batches).await;
                }
                _ => {}
            }
        }

        let batches = self.query_batches(sql)?;
        Ok(SqlDmlOutcome::from_query_batches(batches))
    }
}

fn sanitize_sql_identifier(name: &str) -> String {
    name.trim().trim_matches('"').replace('"', "\"\"")
}

/// Returns `true` if `sql` uses advanced multi-table or analytical SQL constructs (`JOIN`, `WITH`,
/// `OVER (`, `WINDOW`, `PIVOT`, `UNPIVOT`, `QUALIFY`, `UNION`, `INTERSECT`, `EXCEPT`, `yggdryl_*`)
/// that benefit from routing directly to [`YggdrylDuckDb`]!
pub fn sql_prefers_duckdb_engine(sql: &str) -> bool {
    let upper = sql.trim().to_ascii_uppercase();
    if upper.starts_with("WITH ")
        || upper.starts_with("PIVOT ")
        || upper.starts_with("UNPIVOT ")
        || upper.starts_with("DESCRIBE ")
        || upper.starts_with("SUMMARIZE ")
        || upper.starts_with("EXPLAIN ")
        || upper.starts_with("PRAGMA ")
        || upper.starts_with("MERGE ")
        || upper.starts_with("WRITE ")
    {
        return true;
    }
    for kw in [
        " JOIN ",
        "\nJOIN ",
        "\tJOIN ",
        " OVER(",
        " OVER (",
        " WINDOW ",
        " QUALIFY ",
        " PIVOT ",
        " UNPIVOT ",
        " UNION ",
        " INTERSECT ",
        " EXCEPT ",
        " GROUPING SETS",
        " ROLLUP(",
        " CUBE(",
        "YGGDRYL_",
    ] {
        if upper.contains(kw) {
            return true;
        }
    }
    false
}

/// Scans `sql` outside comments and unrelated string literals for `FROM '<uri>'`, `FROM "<uri>"`,
/// `JOIN '<uri>'`, and `JOIN "<uri>"` table references and transparently rewrites Yggdryl URIs
/// (`.xlsx`, `.xlsm`, `#Sheet2`, `?sheet=...`, `.zip#`, `?entry=`, `mem://`, `dram://`, `iceberg://`,
/// `s3://`, `s3tables://`, `hf://`, `http://`, `https://`, `.avro`, `.arrow`, `.ipc`, `.parquet`,
/// `.tsv`, `.csv`, `.json`, `.jsonl`, `.gz`, `.zst`, `.lz4`, `./...`, folders) into `yggdryl_scan('<uri>')`
/// while preserving any trailing table alias (`u`, `AS u`, etc.)!
pub fn rewrite_yggdryl_sql_uris(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 32);
    let mut i = 0usize;
    let mut last_word = String::new();

    while i < len {
        // 1. Preserve `--` line comments verbatim without clobbering `last_word`
        if bytes[i] == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push_str(&sql[start..i]);
            continue;
        }
        // 2. Preserve `/* ... */` block comments verbatim without clobbering `last_word`
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            out.push_str(&sql[start..i]);
            continue;
        }

        let ch = sql[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();

        if ch == '\'' {
            // Parse single-quoted SQL string literal (handling escaped `''`)
            let start = i;
            i += 1;
            let mut unescaped = String::new();
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        unescaped.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let c = sql[i..].chars().next().unwrap();
                unescaped.push(c);
                i += c.len_utf8();
            }
            let literal_with_quotes = &sql[start..i];
            let prev_kw = last_word.to_ascii_uppercase();
            if matches!(prev_kw.as_str(), "FROM" | "JOIN")
                && should_wrap_in_yggdryl_scan(&unescaped)
            {
                out.push_str("yggdryl_scan(");
                out.push_str(literal_with_quotes);
                out.push(')');
            } else {
                out.push_str(literal_with_quotes);
            }
            last_word.clear();
            continue;
        }

        if ch == '"' {
            // Parse double-quoted identifier or double-quoted URI table reference (handling escaped `""`)
            let start = i;
            i += 1;
            let mut unescaped = String::new();
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        unescaped.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let c = sql[i..].chars().next().unwrap();
                unescaped.push(c);
                i += c.len_utf8();
            }
            let literal_with_quotes = &sql[start..i];
            let prev_kw = last_word.to_ascii_uppercase();
            if matches!(prev_kw.as_str(), "FROM" | "JOIN")
                && should_wrap_in_yggdryl_scan(&unescaped)
            {
                out.push_str("yggdryl_scan('");
                out.push_str(&unescaped.replace('\'', "''"));
                out.push_str("')");
            } else {
                out.push_str(literal_with_quotes);
            }
            last_word.clear();
            continue;
        }

        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < len {
                let c = sql[i..].chars().next().unwrap();
                if c.is_ascii_alphanumeric() || c == '_' {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            last_word.clear();
            last_word.push_str(&sql[start..i]);
            out.push_str(&sql[start..i]);
            continue;
        }

        if !ch.is_whitespace() {
            last_word.clear();
        }
        out.push(ch);
        i += ch_len;
    }

    out
}

pub fn should_wrap_in_yggdryl_scan(uri_lit: &str) -> bool {
    let trimmed = uri_lit.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("mem://")
        || lower.starts_with("dram://")
        || lower.starts_with("iceberg://")
        || lower.starts_with("s3://")
        || lower.starts_with("s3a://")
        || lower.starts_with("s3n://")
        || lower.starts_with("s3tables://")
        || lower.starts_with("arn:aws:s3")
        || lower.starts_with("file://")
        || lower.starts_with("local://")
        || lower.starts_with("fs://")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("hf://")
        || lower.starts_with("./")
        || lower.starts_with("../")
        || lower.starts_with(".\\")
        || lower.starts_with("..\\")
        || lower.contains(".zip#")
        || lower.contains(".zip?")
        || lower.ends_with(".zip")
        || trimmed.contains(":\\")
        || (trimmed.len() >= 3
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':'
            && trimmed.as_bytes()[2] == b'/')
    {
        return true;
    }

    // Strip `#Sheet2` fragment and `?sheet=...` query string when checking format extensions!
    let path_only = lower.split(['#', '?']).next().unwrap_or(&lower);
    for ext in [
        ".xlsx", ".xlsm", ".arrow", ".ipc", ".feather", ".avro", ".parquet", ".pq", ".csv",
        ".tsv", ".tab", ".json", ".jsonl", ".ndjson", ".gz", ".gzip", ".zst", ".zstd", ".lz4",
        ".deflate", ".zip", "/", "\\",
    ] {
        if path_only.ends_with(ext) {
            return true;
        }
    }
    if path_only.starts_with('/') && path_only.len() > 1 {
        return true;
    }
    false
}
