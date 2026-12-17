//! DuckPlus helper for DuckDB 1.x Quack servers.
//!
//! DuckPlus embeds DuckDB 2.x, whose quack extension speaks Quack protocol v1
//! no longer — and a 1.x server cannot even parse a 2.x hello. This helper
//! embeds the last DuckDB 1.x engine (1.5.6) with its quack extension and
//! exposes the 0.1.5 `QuackClient` over stdio, so the app reaches 1.x servers
//! through it.
//!
//! Wire format: the app writes one JSON request per line on stdin. The helper
//! answers with one JSON line on stdout; a response carrying `"payload": N`
//! is followed by exactly N raw bytes (an Arrow IPC stream with the result
//! batches). Long jobs (imports, table exports) emit `{"id", "progress"}`
//! frames before the final `{"id", "ok"}` one. `cancel` and `cancel_job` are
//! handled on the reader thread, so they never wait behind a running query.

mod quack;

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow};
use quack::{
    ExportFormat, ExportRows, ImportProgress, ImportTarget, QuackClient, TableExport, TablesFormat,
    TlsMode,
};
use serde_json::{Value, json};

fn main() {
    let state = Arc::new(State::default());
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = req["id"].as_u64().unwrap_or(0);
        match req["op"].as_str().unwrap_or("") {
            // Served inline: must not queue behind a blocked worker.
            "cancel" => {
                if let Some(client) = state.client(&req) {
                    client.cancel();
                }
                send(&json!({"id": id, "ok": true}), &[]);
            }
            "cancel_job" => {
                let job = req["job"].as_u64().unwrap_or(0);
                if let Some(progress) = state.jobs.lock().unwrap().get(&job) {
                    progress.cancelled.store(true, Relaxed);
                }
            }
            _ => {
                let state = state.clone();
                std::thread::spawn(move || {
                    let (reply, payload) = match handle(&state, &req) {
                        Ok((mut reply, payload)) => {
                            reply["id"] = id.into();
                            reply["ok"] = true.into();
                            (reply, payload)
                        }
                        Err(e) => (json!({"id": id, "ok": false, "error": format!("{e:#}")}), Vec::new()),
                    };
                    send(&reply, &payload);
                });
            }
        }
    }
}

#[derive(Default)]
struct State {
    clients: Mutex<HashMap<u64, QuackClient>>,
    jobs: Mutex<HashMap<u64, Arc<ImportProgress>>>,
    next_handle: AtomicU64,
}

impl State {
    fn client(&self, req: &Value) -> Option<QuackClient> {
        let handle = req["handle"].as_u64()?;
        self.clients.lock().unwrap().get(&handle).cloned()
    }

    fn adopt(&self, client: QuackClient) -> u64 {
        let handle = self.next_handle.fetch_add(1, Relaxed) + 1;
        self.clients.lock().unwrap().insert(handle, client);
        handle
    }
}

/// One response frame: the JSON line, then the payload bytes it declares.
fn send(reply: &Value, payload: &[u8]) {
    static OUT: Mutex<()> = Mutex::new(());
    let _guard = OUT.lock().unwrap();
    let mut out = std::io::stdout().lock();
    let _ = serde_json::to_writer(&mut out, reply);
    let _ = out.write_all(b"\n");
    let _ = out.write_all(payload);
    let _ = out.flush();
}

fn text<'a>(req: &'a Value, key: &str) -> Result<&'a str> {
    req[key]
        .as_str()
        .ok_or_else(|| anyhow!("missing field {key}"))
}

fn required(state: &State, req: &Value) -> Result<QuackClient> {
    state.client(req).ok_or_else(|| anyhow!("unknown handle"))
}

fn handle(state: &State, req: &Value) -> Result<(Value, Vec<u8>)> {
    let id = req["id"].as_u64().unwrap_or(0);
    match text(req, "op")? {
        "connect" => {
            let tls = match req["tls"].as_str() {
                Some("disabled") => TlsMode::Disabled,
                _ => TlsMode::Auto,
            };
            let (client, info) = QuackClient::connect(text(req, "endpoint")?, text(req, "token")?, tls)?;
            let handle = state.adopt(client);
            Ok((
                json!({
                    "handle": handle,
                    "version": info.version,
                    "codename": info.codename,
                    "latency_us": info.latency.as_micros() as u64,
                }),
                Vec::new(),
            ))
        }
        "fork" => {
            let client = required(state, req)?.fork()?;
            Ok((json!({"handle": state.adopt(client)}), Vec::new()))
        }
        "close" => {
            if let Some(handle) = req["handle"].as_u64() {
                state.clients.lock().unwrap().remove(&handle);
            }
            Ok((json!({}), Vec::new()))
        }
        "run" => {
            let client = required(state, req)?;
            let max_rows = req["max_rows"].as_u64().unwrap_or(10_000) as usize;
            let result = client.run(text(req, "sql")?, max_rows, req["database"].as_str())?;
            let payload = match result.batches.first() {
                None => Vec::new(),
                Some(first) => {
                    let mut buf = Vec::new();
                    let mut writer =
                        arrow_ipc::writer::StreamWriter::try_new(&mut buf, &first.schema())
                            .context("start IPC stream")?;
                    for batch in &result.batches {
                        writer.write(batch).context("write IPC batch")?;
                    }
                    writer.finish().context("finish IPC stream")?;
                    drop(writer);
                    buf
                }
            };
            Ok((
                json!({
                    "columns": result.columns,
                    "rows": result.rows,
                    "truncated": result.truncated,
                    "elapsed_us": result.elapsed.as_micros() as u64,
                    "payload": payload.len(),
                }),
                payload,
            ))
        }
        "meta_rows" => {
            let rows = required(state, req)?.meta_rows(text(req, "sql")?)?;
            Ok((json!({"rows_data": rows}), Vec::new()))
        }
        "transaction" => {
            let statements: Vec<String> = serde_json::from_value(req["statements"].clone())
                .context("bad statements")?;
            required(state, req)?.execute_transaction(&statements)?;
            Ok((json!({}), Vec::new()))
        }
        "import_csv" => {
            let client = required(state, req)?;
            let target: ImportTarget =
                serde_json::from_value(req["target"].clone()).context("bad target")?;
            let path = std::path::PathBuf::from(text(req, "path")?);
            let progress = Arc::new(ImportProgress::default());
            state.jobs.lock().unwrap().insert(id, progress.clone());
            let ticker = spawn_progress(id, progress.clone());
            let result = client.import_csv(&path, &target, &progress);
            ticker.stop();
            state.jobs.lock().unwrap().remove(&id);
            Ok((json!({"rows_imported": result?}), Vec::new()))
        }
        "export_query" => {
            let client = required(state, req)?;
            let format = match req["format"]["kind"].as_str() {
                Some("sql") => ExportFormat::Sql {
                    table: text(&req["format"], "table")?.to_string(),
                },
                _ => ExportFormat::Csv,
            };
            let rows = ExportRows::Query {
                sql: text(req, "sql")?,
                database: req["database"].as_str(),
            };
            let written = client.export(rows, &format, std::path::Path::new(text(req, "path")?))?;
            Ok((json!({"rows_written": written}), Vec::new()))
        }
        "export_tables" => {
            let client = required(state, req)?;
            let tables: Vec<TableExport> =
                serde_json::from_value(req["tables"].clone()).context("bad tables")?;
            let format: TablesFormat =
                serde_json::from_value(req["format"].clone()).context("bad format")?;
            let done = Arc::new(AtomicU64::new(0));
            let ticker = spawn_counter(id, done.clone());
            let result = client.export_tables(
                &tables,
                &format,
                std::path::Path::new(text(req, "dest")?),
                &done,
            );
            ticker.stop();
            Ok((json!({"rows_written": result?, "done": done.load(Relaxed)}), Vec::new()))
        }
        other => Err(anyhow!("unknown op {other}")),
    }
}

/// Emits `{"id", "progress": {done, total}}` frames while a job runs.
struct Ticker {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Ticker {
    fn stop(mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn spawn_progress(id: u64, progress: Arc<ImportProgress>) -> Ticker {
    tick(move || {
        send(
            &json!({"id": id, "progress": {
                "done": progress.done.load(Relaxed),
                "total": progress.total.load(Relaxed),
            }}),
            &[],
        );
    })
}

fn spawn_counter(id: u64, done: Arc<AtomicU64>) -> Ticker {
    tick(move || {
        send(&json!({"id": id, "progress": {"done": done.load(Relaxed)}}), &[]);
    })
}

fn tick(emit: impl Fn() + Send + 'static) -> Ticker {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::spawn(move || {
        while !stopped.load(Relaxed) {
            emit();
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    Ticker { stop, thread: Some(thread) }
}
