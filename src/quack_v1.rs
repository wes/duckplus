//! Client for the `duckplus-quack1` helper: DuckDB 1.x Quack servers.
//!
//! The quack extension cannot talk across the DuckDB 1.x/2.x line in either
//! direction, so the app's embedded 2.x engine never reaches a 1.x server.
//! When a connection smells like one (see [`super::clean_quack_error`]),
//! [`super::QuackClient::connect`] retries through this module: a helper
//! process embedding DuckDB 1.5.6 runs the proven 0.1.5 `QuackClient` and the
//! app drives it over stdio — JSON requests in, JSON frames out, result rows
//! crossing as Arrow IPC (whose format is stable across Arrow versions).

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value, json};

use super::{
    Column, ExportFormat, ImportProgress, ImportTarget, QueryResult, ServerInfo, TableExport,
    TablesFormat, TlsMode,
};

/// One connection to a 1.x server, through a shared helper process.
pub struct Session {
    helper: Arc<Helper>,
    handle: u64,
}

impl Session {
    pub fn connect(endpoint: &str, token: &str, tls: TlsMode) -> Result<(Self, ServerInfo)> {
        let helper = Helper::spawn()?;
        let frame = helper.call(json!({
            "op": "connect",
            "endpoint": endpoint,
            "token": token,
            "tls": match tls { TlsMode::Auto => "auto", TlsMode::Disabled => "disabled" },
        }))?;
        let info = ServerInfo {
            version: frame.json["version"].as_str().unwrap_or_default().to_string(),
            codename: frame.json["codename"].as_str().unwrap_or_default().to_string(),
            latency: std::time::Duration::from_micros(frame.json["latency_us"].as_u64().unwrap_or(0)),
        };
        let handle = frame.json["handle"]
            .as_u64()
            .ok_or_else(|| anyhow!("helper returned no handle"))?;
        Ok((Self { helper, handle }, info))
    }

    pub fn fork(&self) -> Result<Self> {
        let frame = self.helper.call(json!({"op": "fork", "handle": self.handle}))?;
        let handle = frame.json["handle"]
            .as_u64()
            .ok_or_else(|| anyhow!("helper returned no handle"))?;
        Ok(Self { helper: self.helper.clone(), handle })
    }

    pub fn run(&self, sql: &str, max_rows: usize, database: Option<&str>) -> Result<QueryResult> {
        let started = Instant::now();
        let frame = self.helper.call(json!({
            "op": "run",
            "handle": self.handle,
            "sql": sql,
            "max_rows": max_rows,
            "database": database,
        }))?;
        let columns: Vec<Column> = serde_json::from_value(frame.json["columns"].clone())
            .context("bad columns from helper")?;
        let mut batches = Vec::new();
        let mut offsets = Vec::new();
        let mut rows = 0usize;
        if !frame.payload.is_empty() {
            let reader =
                arrow_ipc::reader::StreamReader::try_new(std::io::Cursor::new(&frame.payload), None)
                    .context("bad IPC stream from helper")?;
            for batch in reader {
                let batch = batch.context("bad IPC batch from helper")?;
                if batch.num_rows() == 0 {
                    continue;
                }
                offsets.push(rows);
                rows += batch.num_rows();
                batches.push(batch);
            }
        }
        Ok(QueryResult {
            columns,
            batches,
            offsets,
            rows,
            truncated: frame.json["truncated"].as_bool().unwrap_or(false),
            elapsed: started.elapsed(),
        })
    }

    pub fn cancel(&self) {
        let _ = self.helper.notify(json!({"op": "cancel", "handle": self.handle}));
    }

    pub fn meta_rows(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let frame = self
            .helper
            .call(json!({"op": "meta_rows", "handle": self.handle, "sql": sql}))?;
        serde_json::from_value(frame.json["rows_data"].clone()).context("bad rows from helper")
    }

    pub fn execute_transaction(&self, statements: &[String]) -> Result<()> {
        self.helper
            .call(json!({"op": "transaction", "handle": self.handle, "statements": statements}))
            .map(|_| ())
    }

    pub fn import_csv(
        &self,
        path: &Path,
        target: &ImportTarget,
        progress: &ImportProgress,
    ) -> Result<u64> {
        let mut cancel_sent = false;
        let frame = self.helper.call_stream(
            json!({
                "op": "import_csv",
                "handle": self.handle,
                "path": path.to_string_lossy(),
                "target": target,
            }),
            |helper, job, p| {
                if let Some(done) = p["done"].as_u64() {
                    progress.done.store(done, Relaxed);
                }
                if let Some(total) = p["total"].as_u64() {
                    progress.total.store(total, Relaxed);
                }
                if progress.cancelled.load(Relaxed) && !cancel_sent {
                    cancel_sent = true;
                    let _ = helper.notify(json!({"op": "cancel_job", "job": job}));
                }
            },
        )?;
        Ok(frame.json["rows_imported"].as_u64().unwrap_or(0))
    }

    pub fn export_query(
        &self,
        sql: &str,
        database: Option<&str>,
        format: &ExportFormat,
        path: &Path,
    ) -> Result<u64> {
        let format = match format {
            ExportFormat::Csv => json!({"kind": "csv"}),
            ExportFormat::Sql { table } => json!({"kind": "sql", "table": table}),
        };
        let frame = self.helper.call(json!({
            "op": "export_query",
            "handle": self.handle,
            "sql": sql,
            "database": database,
            "format": format,
            "path": path.to_string_lossy(),
        }))?;
        Ok(frame.json["rows_written"].as_u64().unwrap_or(0))
    }

    pub fn export_tables(
        &self,
        tables: &[TableExport],
        format: &TablesFormat,
        dest: &Path,
        done: &AtomicU64,
    ) -> Result<u64> {
        let frame = self.helper.call_stream(
            json!({
                "op": "export_tables",
                "handle": self.handle,
                "tables": tables,
                "format": format,
                "dest": dest.to_string_lossy(),
            }),
            |_, _, p| {
                if let Some(d) = p["done"].as_u64() {
                    done.store(d, Relaxed);
                }
            },
        )?;
        done.store(frame.json["done"].as_u64().unwrap_or(0), Relaxed);
        Ok(frame.json["rows_written"].as_u64().unwrap_or(0))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.helper.notify(json!({"op": "close", "handle": self.handle}));
    }
}

/// One response frame from the helper.
struct Frame {
    json: Value,
    payload: Vec<u8>,
}

/// A running helper process; shared by a session and its forks, killed when
/// the last one drops.
struct Helper {
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Frame>>>,
    next_id: AtomicU64,
    /// Last few stderr lines, for error messages when the helper dies.
    stderr: Arc<Mutex<VecDeque<String>>>,
}

impl Helper {
    fn spawn() -> Result<Arc<Self>> {
        let path = helper_path()?;
        let mut child = Command::new(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("couldn't start {}", path.display()))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let tail: Arc<Mutex<VecDeque<String>>> = Arc::default();
        let helper = Arc::new(Self {
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            pending: Mutex::default(),
            next_id: AtomicU64::new(0),
            stderr: tail.clone(),
        });
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                let mut tail = tail.lock().unwrap();
                if tail.len() >= 8 {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        });
        helper.start_reader(stdout);
        Ok(helper)
    }

    /// Route response frames to their waiting calls. Holds only a weak
    /// reference, so dropping the last session kills the helper.
    fn start_reader(self: &Arc<Self>, stdout: std::process::ChildStdout) {
        let helper = Arc::downgrade(self);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let Ok(json) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let mut payload = Vec::new();
                if let Some(n) = json["payload"].as_u64() {
                    payload.resize(n as usize, 0);
                    if reader.read_exact(&mut payload).is_err() {
                        break;
                    }
                }
                let Some(helper) = helper.upgrade() else { break };
                let Some(id) = json["id"].as_u64() else { continue };
                let last = json.get("ok").is_some();
                let sender = if last {
                    helper.pending.lock().unwrap().remove(&id)
                } else {
                    helper.pending.lock().unwrap().get(&id).cloned()
                };
                if let Some(sender) = sender {
                    let _ = sender.send(Frame { json, payload });
                }
            }
            // Helper gone: fail everything still waiting.
            if let Some(helper) = helper.upgrade() {
                helper.pending.lock().unwrap().clear();
            }
        });
    }

    fn send_line(&self, req: &Value) -> Result<()> {
        let mut stdin = self.stdin.lock().unwrap();
        writeln!(stdin, "{req}").context("the DuckDB 1.x helper is gone")?;
        stdin.flush().context("the DuckDB 1.x helper is gone")
    }

    /// Fire and forget (cancels, closes).
    fn notify(&self, mut req: Value) -> Result<()> {
        req["id"] = self.next_id.fetch_add(1, Relaxed).into();
        self.send_line(&req)
    }

    fn call(&self, req: Value) -> Result<Frame> {
        self.call_stream(req, |_, _, _| {})
    }

    /// Send one request and wait for its final frame; `on_progress` sees each
    /// progress frame along the way (plus this helper and the request id, so
    /// it can send a cancel).
    fn call_stream(
        &self,
        mut req: Value,
        mut on_progress: impl FnMut(&Helper, u64, &Value),
    ) -> Result<Frame> {
        let id = self.next_id.fetch_add(1, Relaxed);
        req["id"] = id.into();
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        if let Err(e) = self.send_line(&req) {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        loop {
            let Ok(frame) = rx.recv() else {
                bail!("the DuckDB 1.x helper exited{}", self.stderr_tail());
            };
            if frame.json.get("ok").is_none() {
                if let Some(progress) = frame.json.get("progress") {
                    on_progress(self, id, progress);
                }
                continue;
            }
            if frame.json["ok"].as_bool() == Some(true) {
                return Ok(frame);
            }
            bail!(
                "{}",
                frame.json["error"].as_str().unwrap_or("helper call failed")
            );
        }
    }

    fn stderr_tail(&self) -> String {
        let tail = self.stderr.lock().unwrap();
        if tail.is_empty() {
            String::new()
        } else {
            format!(":\n{}", tail.iter().cloned().collect::<Vec<_>>().join("\n"))
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.lock().unwrap().kill();
        let _ = self.child.lock().unwrap().wait();
    }
}

/// Where the helper binary lives: `$DUCKPLUS_QUACK1`, next to the app binary
/// (Contents/MacOS in the bundle), or — in dev and tests — the helper crate's
/// own target directory (it builds standalone; see crates/quack1/Cargo.toml).
fn helper_path() -> Result<std::path::PathBuf> {
    if let Ok(path) = std::env::var("DUCKPLUS_QUACK1") {
        return Ok(path.into());
    }
    let exe = std::env::current_exe().context("no current exe")?;
    for dir in exe.ancestors().skip(1).take(4) {
        let candidate = dir.join("duckplus-quack1");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if cfg!(debug_assertions) {
        for profile in ["debug", "release"] {
            let candidate = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("crates/quack1/target")
                .join(profile)
                .join("duckplus-quack1");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!(
        "the DuckDB 1.x helper (duckplus-quack1) isn't next to {} — \
         build it with: cargo build --release --manifest-path crates/quack1/Cargo.toml",
        exe.display()
    )
}
