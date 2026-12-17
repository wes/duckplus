#![allow(dead_code)]
//! Database client: a remote Quack server or a local DuckDB file.
//!
//! For Quack, DuckPlus embeds an in-memory DuckDB whose only job is to speak
//! the protocol. It ATTACHes the server once per lane (see [`Lane`]) and ships
//! every statement through `quack_query_by_name(session, sql)`, so the full
//! remote dialect is available. That's one HTTP request per statement, where a
//! stateless `quack_query(endpoint, sql, token := ...)` costs three (open, run,
//! close), each on a fresh HTTPS connection. Local files are opened directly by the embedded engine.
//! Either way results arrive as Arrow batches, formatted lazily — only the
//! cells on screen are ever turned into strings.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use duckdb::arrow::array::{Array, RecordBatch};
use duckdb::arrow::compute::{SortOptions, cast, concat, sort_to_indices};
use duckdb::arrow::datatypes::{DataType, Schema};
use duckdb::arrow::util::display::{ArrayFormatter, FormatOptions};
use duckdb::vtab::arrow::{ArrowVTab, arrow_recordbatch_to_query_params};
use duckdb::{AccessMode, Config, Connection, InterruptHandle};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TlsMode {
    /// Let Quack decide: plain HTTP for localhost, HTTPS everywhere else.
    #[default]
    Auto,
    /// Force plain HTTP (e.g. a server on a private network).
    Disabled,
}

/// Normalize whatever the user pasted into a `quack:host[:port]` URI.
pub fn normalize_endpoint(input: &str) -> String {
    let s = input.trim().trim_end_matches('/');
    let s = s
        .strip_prefix("quack://")
        .or_else(|| s.strip_prefix("quack:"))
        .or_else(|| s.strip_prefix("https://"))
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let s = s.trim_end_matches("/quack");
    if s.is_empty() {
        "quack:localhost".into()
    } else {
        format!("quack:{s}")
    }
}

pub fn sql_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

#[derive(Clone)]
pub struct QuackClient {
    inner: Arc<Inner>,
}

struct Remote {
    endpoint: String,
    token: String,
    tls: TlsMode,
    /// Server sessions this handle runs SQL on, one per [`Lane`].
    query: Mutex<Session>,
    meta: Mutex<Session>,
    /// Cleared when ATTACH fails but a stateless call works; from then on
    /// every call goes through `quack_query`.
    attach_ok: AtomicBool,
    /// The server's default database, fetched when a lane has to leave a
    /// database it `USE`d.
    default_db: Mutex<Option<String>>,
}

impl Remote {
    fn new(endpoint: &str, token: &str, tls: TlsMode) -> Self {
        Self {
            endpoint: normalize_endpoint(endpoint),
            token: token.to_string(),
            tls,
            query: Mutex::default(),
            meta: Mutex::default(),
            attach_ok: AtomicBool::new(true),
            default_db: Mutex::default(),
        }
    }

    /// `ATTACH` for this server under `alias`.
    fn attach_sql(&self, alias: &str) -> String {
        let mut sql = format!(
            "ATTACH {} AS {} (TOKEN {}",
            sql_literal(&self.endpoint),
            quote_ident(alias),
            sql_literal(&self.token)
        );
        if self.tls == TlsMode::Disabled {
            sql.push_str(", DISABLE_SSL true");
        }
        sql.push(')');
        sql
    }
}

/// Which server session a call runs on. User queries and schema lookups get
/// separate sessions so neither waits behind the other.
#[derive(Clone, Copy, PartialEq)]
enum Lane {
    Query,
    Meta,
}

/// One attached server session. Its state sticks between calls (temp tables,
/// `SET`, `USE`), like any database client's connection.
#[derive(Default)]
struct Session {
    /// Name it's attached under; `None` until first use, or after it was
    /// abandoned or lost.
    alias: Option<String>,
    /// We sent a `USE` on it, so "no database" means switching back.
    switched: bool,
    /// A call is in flight on it.
    busy: bool,
}

/// Local databases already open in this process, so a second window (or a
/// second saved connection) on the same file shares it instead of failing on
/// DuckDB's file lock.
static LOCAL: LazyLock<Mutex<HashMap<(PathBuf, bool), Weak<Inner>>>> =
    LazyLock::new(Default::default);

struct Inner {
    /// `None` for a local database file.
    remote: Option<Remote>,
    /// Template connection; every user query runs on its own clone so a
    /// cancelled (abandoned) query never blocks the next one.
    base: Mutex<Connection>,
    /// Separate connection so schema/admin lookups never wait behind a long query.
    meta: Mutex<Connection>,
    /// Interrupt handle of the query currently in flight.
    running: Mutex<Option<Arc<InterruptHandle>>>,
}

#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub version: String,
    pub codename: String,
    pub latency: Duration,
}

impl QuackClient {
    /// Spin up the local engine, load Quack and verify the endpoint + token.
    pub fn connect(endpoint: &str, token: &str, tls: TlsMode) -> Result<(Self, ServerInfo)> {
        let conn = Connection::open_in_memory().context("failed to start embedded DuckDB")?;
        conn.execute_batch("INSTALL quack; LOAD quack;")
            .context("failed to load the quack extension")?;
        let meta = conn.try_clone()?;
        let client = Self {
            inner: Arc::new(Inner {
                remote: Some(Remote::new(endpoint, token, tls)),
                base: Mutex::new(conn),
                meta: Mutex::new(meta),
                running: Mutex::new(None),
            }),
        };
        let info = client.ping()?;
        client.warm_query_lane();
        Ok((client, info))
    }

    /// Open a DuckDB database file in-process.
    pub fn connect_local(path: &Path, read_only: bool) -> Result<(Self, ServerInfo)> {
        let path = path
            .canonicalize()
            .with_context(|| format!("{} not found", path.display()))?;
        let key = (path.clone(), read_only);
        let existing = LOCAL.lock().unwrap().get(&key).and_then(Weak::upgrade);
        let client = match existing {
            Some(inner) => Self { inner }.fork()?,
            None => {
                let mode = if read_only {
                    AccessMode::ReadOnly
                } else {
                    AccessMode::ReadWrite
                };
                let conn = Connection::open_with_flags(&path, Config::default().access_mode(mode)?)
                    .map_err(|e| anyhow!("{e}"))?;
                let meta = conn.try_clone()?;
                Self {
                    inner: Arc::new(Inner {
                        remote: None,
                        base: Mutex::new(conn),
                        meta: Mutex::new(meta),
                        running: Mutex::new(None),
                    }),
                }
            }
        };
        LOCAL
            .lock()
            .unwrap()
            .insert(key, Arc::downgrade(&client.inner));
        let info = client.ping()?;
        Ok((client, info))
    }

    pub fn is_local(&self) -> bool {
        self.inner.remote.is_none()
    }

    /// A second handle on the same database with its own connections, so its
    /// queries (and cancels) never interfere with this one's.
    pub fn fork(&self) -> Result<Self> {
        let base = self.inner.base.lock().unwrap().try_clone()?;
        let meta = base.try_clone()?;
        Ok(Self {
            inner: Arc::new(Inner {
                remote: self.inner.remote.as_ref().map(|r| {
                    let fresh = Remote::new(&r.endpoint, &r.token, r.tls);
                    fresh.attach_ok.store(r.attach_ok.load(Relaxed), Relaxed);
                    fresh
                }),
                base: Mutex::new(base),
                meta: Mutex::new(meta),
                running: Mutex::new(None),
            }),
        })
        .inspect(Self::warm_query_lane)
    }

    /// Attach the query session in the background, so the first query
    /// doesn't pay for it.
    fn warm_query_lane(&self) {
        if self.is_local() {
            return;
        }
        let client = self.clone();
        std::thread::spawn(move || {
            let remote = client.inner.remote.as_ref().unwrap();
            if remote.attach_ok.load(Relaxed) && remote.query.lock().unwrap().alias.is_none() {
                if let Ok(alias) = client.attach(remote) {
                    client.adopt(&remote.query, alias);
                }
            }
        });
    }

    /// Attach a new server session and return its alias.
    fn attach(&self, remote: &Remote) -> Result<String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let alias = format!("quack_session_{}", NEXT.fetch_add(1, Relaxed));
        let conn = self.inner.base.lock().unwrap().try_clone()?;
        conn.execute_batch(&remote.attach_sql(&alias))
            .map_err(|e| self.clean_error(e))?;
        Ok(alias)
    }

    /// Make `alias` the lane's session, unless another thread got there
    /// first (then it's closed). Sessions are attached outside the lock so a
    /// slow ATTACH never blocks `cancel` on the UI thread.
    fn adopt(&self, slot: &Mutex<Session>, alias: String) {
        let mut session = slot.lock().unwrap();
        if session.alias.is_none() {
            *session = Session { alias: Some(alias), ..Default::default() };
        } else {
            drop(session);
            self.detach(&alias);
        }
    }

    /// Close a server session (best effort).
    fn detach(&self, alias: &str) {
        if let Ok(conn) = self.inner.base.lock().unwrap().try_clone() {
            let _ = conn.execute_batch(&format!("DETACH {}", quote_ident(alias)));
        }
    }

    /// Ship `sql` to the server on `lane`'s session and hand `run` the local
    /// SQL that does it. `database` (query lane) is `USE`d first; `None`
    /// switches back to the server's default if an earlier call left it.
    /// A session the server has forgotten is replaced and the call retried
    /// once (the server rejects those before running anything).
    fn remote_call<T>(
        &self,
        lane: Lane,
        sql: &str,
        database: Option<&str>,
        run: impl Fn(&str) -> duckdb::Result<T>,
    ) -> Result<T> {
        let remote = self.inner.remote.as_ref().expect("remote client");
        let stateless = |sql: &str| {
            let script = match database {
                Some(db) => format!("USE {};\n{sql}", quote_ident(db)),
                None => sql.to_string(),
            };
            run(&self.wrap(&script)).map_err(|e| self.clean_error(e))
        };
        if !remote.attach_ok.load(Relaxed) {
            return stateless(sql);
        }
        let back_to = match (database, lane) {
            (None, Lane::Query) if remote.query.lock().unwrap().switched => {
                Some(self.default_database(remote)?)
            }
            _ => None,
        };
        let slot = match lane {
            Lane::Query => &remote.query,
            Lane::Meta => &remote.meta,
        };
        let mut retried = false;
        loop {
            let needs_session = {
                let mut session = slot.lock().unwrap();
                if session.busy && lane == Lane::Query {
                    // Still running an abandoned query: start a fresh session
                    // rather than queue behind it. Its runner detaches it.
                    *session = Session::default();
                }
                session.alias.is_none()
            };
            if needs_session {
                match self.attach(remote) {
                    Ok(alias) => self.adopt(slot, alias),
                    Err(e) => {
                        // ATTACH can't reach this server: if a stateless call
                        // can, use that from now on.
                        let result = stateless(sql);
                        if result.is_ok() {
                            remote.attach_ok.store(false, Relaxed);
                            return result;
                        }
                        return Err(e);
                    }
                }
            }
            let (alias, script) = {
                let mut session = slot.lock().unwrap();
                let Some(alias) = session.alias.clone() else {
                    continue; // cancelled while attaching; try again
                };
                let script = match (database, &back_to) {
                    (Some(db), _) => {
                        session.switched = true;
                        format!("USE {};\n{sql}", quote_ident(db))
                    }
                    (None, Some(db)) if session.switched => {
                        session.switched = false;
                        format!("USE {};\n{sql}", quote_ident(db))
                    }
                    _ => sql.to_string(),
                };
                session.busy = true;
                (alias, script)
            };
            let result = run(&format!(
                "SELECT * FROM quack_query_by_name({}, {})",
                sql_literal(&alias),
                sql_literal(&script)
            ));
            let lost = matches!(&result, Err(e) if e.to_string().contains("Invalid connection id"));
            let orphaned = {
                let mut session = slot.lock().unwrap();
                if session.alias.as_deref() == Some(alias.as_str()) {
                    session.busy = false;
                    if lost {
                        *session = Session::default();
                    }
                    lost
                } else {
                    true
                }
            };
            if orphaned {
                self.detach(&alias);
            }
            if lost && !retried {
                retried = true;
                continue;
            }
            return result.map_err(|e| self.clean_error(e));
        }
    }

    /// The server's default database (what "All databases" queries run in).
    fn default_database(&self, remote: &Remote) -> Result<String> {
        if let Some(db) = remote.default_db.lock().unwrap().clone() {
            return Ok(db);
        }
        // The meta lane never `USE`s, so it's still on the default.
        let db = self
            .meta_rows("SELECT current_database()")?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten())
            .ok_or_else(|| anyhow!("couldn't find the default database"))?;
        *remote.default_db.lock().unwrap() = Some(db.clone());
        Ok(db)
    }

    pub fn ping(&self) -> Result<ServerInfo> {
        let started = Instant::now();
        let rows = self.meta_rows("SELECT library_version, codename FROM pragma_version()")?;
        let row = rows
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("empty version response"))?;
        Ok(ServerInfo {
            version: row.first().cloned().flatten().unwrap_or_default(),
            codename: row.get(1).cloned().flatten().unwrap_or_default(),
            latency: started.elapsed(),
        })
    }

    fn wrap(&self, sql: &str) -> String {
        let Some(remote) = &self.inner.remote else {
            return sql.to_string();
        };
        let mut q = format!(
            "SELECT * FROM quack_query({}, {}, token := {}",
            sql_literal(&remote.endpoint),
            sql_literal(sql),
            sql_literal(&remote.token),
        );
        if remote.tls == TlsMode::Disabled {
            q.push_str(", disable_ssl := true");
        }
        q.push(')');
        q
    }

    /// Run user SQL, with `database` (if any) as the default catalog. Stops
    /// pulling batches once `max_rows` is reached.
    pub fn run(&self, sql: &str, max_rows: usize, database: Option<&str>) -> Result<QueryResult> {
        let started = Instant::now();
        let conn = self.inner.base.lock().unwrap().try_clone()?;
        *self.inner.running.lock().unwrap() = Some(conn.interrupt_handle());
        let (schema, batches, offsets, total, truncated) = if self.is_local() {
            // Every local query runs on a fresh connection, so the USE has
            // to come with it.
            if let Some(db) = database {
                conn.execute_batch(&format!("USE {}", quote_ident(db)))
                    .map_err(|e| self.clean_error(e))?;
            }
            // Only one statement can be prepared locally, so run the leading
            // ones first and show the last.
            let mut statements = split_statements(sql);
            let last = statements.pop().unwrap_or_else(|| sql.to_string());
            if !statements.is_empty() {
                conn.execute_batch(&statements.join(";\n"))
                    .map_err(|e| self.clean_error(e))?;
            }
            collect_arrow(&conn, &last, max_rows).map_err(|e| self.clean_error(e))?
        } else {
            self.remote_call(Lane::Query, sql, database, |q| collect_arrow(&conn, q, max_rows))?
        };
        let columns = schema
            .fields()
            .iter()
            .map(|f| Column {
                name: f.name().clone(),
                type_name: duck_type_name(f.data_type()),
                numeric: is_numeric(f.data_type()),
            })
            .collect();
        Ok(QueryResult {
            columns,
            batches,
            offsets,
            rows: total,
            truncated,
            elapsed: started.elapsed(),
        })
    }

    /// Interrupt the query in flight. Quack has no remote cancel yet, so the
    /// server may keep computing; callers should abandon the pending result.
    pub fn cancel(&self) {
        if let Some(handle) = self.inner.running.lock().unwrap().take() {
            handle.interrupt();
        }
        // The server keeps running it, so the next query gets a new session
        // instead of waiting; the abandoned one is closed when it finishes.
        if let Some(remote) = &self.inner.remote {
            let mut session = remote.query.lock().unwrap();
            if session.busy {
                *session = Session::default();
            }
        }
    }

    /// Small helper for metadata lookups: everything comes back as strings.
    pub fn meta_rows(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let conn = self.inner.meta.lock().unwrap();
        let read = |q: &str| -> duckdb::Result<Vec<Vec<Option<String>>>> {
            let mut stmt = conn.prepare(&format!("SELECT COLUMNS(*)::VARCHAR FROM ({q})"))?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let ncols = row.as_ref().column_count();
                let mut r = Vec::with_capacity(ncols);
                for i in 0..ncols {
                    r.push(row.get::<_, Option<String>>(i)?);
                }
                out.push(r);
            }
            Ok(out)
        };
        if self.is_local() {
            read(sql).map_err(|e| self.clean_error(e))
        } else {
            self.remote_call(Lane::Meta, sql, None, read)
        }
    }

    /// The table's best declared row key: its primary key, else its first
    /// UNIQUE constraint. `None` if it declares neither (DuckLake tables never do).
    pub fn declared_key(&self, rel: &Relation) -> Result<Option<(KeyKind, Vec<String>)>> {
        let rows = self.meta_rows(&format!(
            "SELECT constraint_type, constraint_index, col FROM ( \
               SELECT constraint_type, constraint_index, \
                      unnest(constraint_column_names) AS col, \
                      generate_subscripts(constraint_column_names, 1) AS pos \
               FROM duckdb_constraints() \
               WHERE constraint_type IN ('PRIMARY KEY', 'UNIQUE') \
                 AND database_name = {} AND schema_name = {} AND table_name = {}) \
             ORDER BY constraint_type <> 'PRIMARY KEY', constraint_index, pos",
            sql_literal(&rel.database),
            sql_literal(&rel.schema),
            sql_literal(&rel.name),
        ))?;
        let get = |r: &[Option<String>], i: usize| r.get(i).cloned().flatten().unwrap_or_default();
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        let (kind, index) = (get(first, 0), get(first, 1));
        let columns = rows
            .iter()
            .take_while(|r| get(r, 0) == kind && get(r, 1) == index)
            .map(|r| get(r, 2))
            .collect();
        let kind = if kind == "PRIMARY KEY" {
            KeyKind::Primary
        } else {
            KeyKind::Unique
        };
        Ok(Some((kind, columns)))
    }

    /// Run statements in one transaction: all of them apply, or none do.
    pub fn execute_transaction(&self, statements: &[String]) -> Result<()> {
        let body = statements.join(";\n");
        if self.is_local() {
            let conn = self.inner.base.lock().unwrap().try_clone()?;
            conn.execute_batch("BEGIN TRANSACTION")?;
            if let Err(e) = conn.execute_batch(&body) {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(self.clean_error(e));
            }
            conn.execute_batch("COMMIT")
                .map_err(|e| self.clean_error(e))
        } else {
            // On the meta lane, whose calls take turns (its connection is
            // locked for each), so it never overlaps a schema lookup.
            let conn = self.inner.meta.lock().unwrap();
            let exec = |q: &str| conn.prepare(q).and_then(|mut stmt| stmt.query([]).map(|_| ()));
            let script = format!("BEGIN TRANSACTION;\n{body};\nCOMMIT;");
            let result = self.remote_call(Lane::Meta, &script, None, exec);
            if result.is_err() {
                // The session outlives the call, so don't leave a failed
                // transaction open on it.
                let _ = self.remote_call(Lane::Meta, "ROLLBACK", None, exec);
            }
            result
        }
    }

    /// Load a CSV file on this machine into a new table. The file is parsed
    /// locally (DuckDB's sniffer picks the column types), then written in
    /// chunks so `progress` can follow along. Each import has its own
    /// connection, so several can run at once. A failed or cancelled import
    /// leaves no table behind.
    pub fn import_csv(
        &self,
        path: &Path,
        target: &ImportTarget,
        progress: &ImportProgress,
    ) -> Result<u64> {
        let default_db = self
            .meta_rows("SELECT current_database()")?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten())
            .ok_or_else(|| anyhow!("couldn't find the default database"))?;
        let database = target.database.clone().unwrap_or_else(|| default_db.clone());
        let exists = self.meta_rows(&format!(
            "SELECT 1 FROM ( \
               SELECT database_name, schema_name, table_name AS name FROM duckdb_tables() \
               UNION ALL SELECT database_name, schema_name, view_name FROM duckdb_views()) \
             WHERE lower(database_name) = lower({}) AND lower(schema_name) = lower({}) \
               AND lower(name) = lower({})",
            sql_literal(&database),
            sql_literal(&target.schema),
            sql_literal(&target.table),
        ))?;
        if !exists.is_empty() {
            bail!("{}.{} already exists", target.schema, target.table);
        }
        let final_name = format!(
            "{}.{}.{}",
            quote_ident(&database),
            quote_ident(&target.schema),
            quote_ident(&target.table)
        );
        let tmp = format!("__duckplus_import_{}", uuid::Uuid::new_v4().simple());

        // `dest` is where chunks go, as `conn` sees it; `finish` is a server
        // script that moves them into place when that isn't `final_name`.
        let (conn, dest, finish) = match &self.inner.remote {
            None => {
                let conn = self.inner.base.lock().unwrap().try_clone()?;
                (conn, final_name.clone(), None)
            }
            Some(remote) => {
                // Quack only reaches the server's default database this way.
                let conn = Connection::open_in_memory()?;
                conn.execute_batch(&format!("LOAD quack; {}", remote.attach_sql("remote")))
                    .map_err(|e| self.clean_error(e))?;
                if database.eq_ignore_ascii_case(&default_db) {
                    let dest = format!(
                        "remote.{}.{}",
                        quote_ident(&target.schema),
                        quote_ident(&target.table)
                    );
                    (conn, dest, None)
                } else {
                    let staged = format!("{}.main.{}", quote_ident(&default_db), quote_ident(&tmp));
                    let finish = format!(
                        "CREATE TABLE {final_name} AS FROM {staged}; DROP TABLE {staged};"
                    );
                    (conn, format!("remote.main.{}", quote_ident(&tmp)), Some(finish))
                }
            }
        };

        let stage = quote_ident(&tmp);
        conn.execute_batch(&format!(
            "CREATE TEMP TABLE {stage} AS SELECT * FROM read_csv({})",
            sql_literal(&path.to_string_lossy())
        ))
        .map_err(|e| self.clean_error(e))?;
        let total: u64 = conn
            .query_row(&format!("SELECT count(*) FROM {stage}"), [], |r| r.get(0))
            .map_err(|e| self.clean_error(e))?;
        progress.total.store(total.max(1), Relaxed);

        let mut created = false;
        let result = (|| -> Result<()> {
            conn.execute_batch(&format!("CREATE TABLE {dest} AS FROM {stage} LIMIT 0"))
                .map_err(|e| self.clean_error(e))?;
            created = true;
            let chunk = (total / 100).clamp(10_000, 250_000);
            let mut at = 0;
            while at < total {
                if progress.cancelled.load(Relaxed) {
                    bail!("Cancelled");
                }
                let end = (at + chunk).min(total);
                conn.execute_batch(&format!(
                    "INSERT INTO {dest} SELECT * FROM {stage} WHERE rowid >= {at} AND rowid < {end}"
                ))
                .map_err(|e| self.clean_error(e))?;
                at = end;
                progress.done.store(at, Relaxed);
            }
            if progress.cancelled.load(Relaxed) {
                bail!("Cancelled");
            }
            if let Some(script) = &finish {
                conn.prepare(&format!(
                    "SELECT * FROM quack_query_by_name('remote', {})",
                    sql_literal(script)
                ))
                .and_then(|mut stmt| stmt.query([]).map(|_| ()))
                    .map_err(|e| self.clean_error(e))?;
            }
            Ok(())
        })();
        if result.is_err() && created {
            let _ = conn.execute_batch(&format!("DROP TABLE IF EXISTS {dest}"));
        }
        let _ = conn.execute_batch(&format!("DROP TABLE IF EXISTS {stage}"));
        result.map(|()| {
            progress.done.store(total.max(1), Relaxed);
            total
        })
    }

    /// Write result rows to `path` as CSV, or as SQL that recreates them.
    /// The rows are staged in a temp table in the embedded DuckDB, so DuckDB
    /// writes the CSV and knows each column's exact type for the SQL.
    pub fn export(&self, rows: ExportRows, format: &ExportFormat, path: &Path) -> Result<u64> {
        let conn = self.inner.base.lock().unwrap().try_clone()?;
        let stage = quote_ident(&format!("__duckplus_export_{}", uuid::Uuid::new_v4().simple()));
        let result = (|| -> Result<u64> {
            match rows {
                ExportRows::Loaded(r) => {
                    // Already registered on this database is fine.
                    let _ = conn.register_table_function::<ArrowVTab>("arrow");
                    if r.batches.is_empty() {
                        let cols: Vec<String> = r
                            .columns
                            .iter()
                            .map(|c| format!("{} VARCHAR", quote_ident(&c.name)))
                            .collect();
                        conn.execute_batch(&format!("CREATE TEMP TABLE {stage} ({})", cols.join(", ")))?;
                    }
                    for (i, batch) in r.batches.iter().enumerate() {
                        let sql = if i == 0 {
                            format!("CREATE TEMP TABLE {stage} AS SELECT * FROM arrow(?, ?)")
                        } else {
                            format!("INSERT INTO {stage} SELECT * FROM arrow(?, ?)")
                        };
                        conn.prepare(&sql)?
                            .execute(arrow_recordbatch_to_query_params(batch.clone()))?;
                    }
                }
                ExportRows::Query { sql, database } if self.is_local() => {
                    if let Some(db) = database {
                        conn.execute_batch(&format!("USE {}", quote_ident(db)))?;
                    }
                    let sql = sql.trim().trim_end_matches(';');
                    conn.execute_batch(&format!("CREATE TEMP TABLE {stage} AS {sql}"))
                        .map_err(|e| self.clean_error(e))?;
                }
                ExportRows::Query { sql, database } => {
                    self.remote_call(Lane::Query, sql, database, |q| {
                        conn.execute_batch(&format!("CREATE TEMP TABLE {stage} AS {q}"))
                    })?;
                }
            }
            let count: u64 = conn.query_row(&format!("SELECT count(*) FROM {stage}"), [], |r| r.get(0))?;
            match format {
                ExportFormat::Csv => conn.execute_batch(&format!(
                    "COPY {stage} TO {} (HEADER, DELIMITER ',')",
                    sql_literal(&path.to_string_lossy())
                ))?,
                ExportFormat::Sql { table } => write_sql(&conn, &stage, table, path)?,
            }
            Ok(count)
        })();
        let _ = conn.execute_batch(&format!("DROP TABLE IF EXISTS {stage}"));
        result
    }

    /// Export several tables. SQL is one script at `dest`; CSV is a file per
    /// table, into `dest` when it's a folder or at `dest` for a single table.
    /// Rows stream from the server straight to the file. `done` counts the
    /// tables finished so far. Returns the rows written.
    pub fn export_tables(
        &self,
        tables: &[TableExport],
        format: &TablesFormat,
        dest: &Path,
        done: &AtomicU64,
    ) -> Result<u64> {
        let conn = self.inner.base.lock().unwrap().try_clone()?;
        let mut total = 0;
        match format {
            TablesFormat::Sql { gzip } => {
                let mut out = Output::create(dest, *gzip)?;
                writeln!(out, "-- Exported from DuckPlus")?;
                let mut schemas: Vec<&str> = tables
                    .iter()
                    .filter(|t| t.structure && t.rel.schema != "main")
                    .map(|t| t.rel.schema.as_str())
                    .collect();
                schemas.dedup();
                for schema in schemas {
                    writeln!(out, "CREATE SCHEMA IF NOT EXISTS {};", quote_ident(schema))?;
                }
                for t in tables {
                    let name = portable_name(&t.rel);
                    writeln!(out, "\n-- {}.{}", t.rel.schema, t.rel.name)?;
                    if t.drop {
                        writeln!(out, "DROP TABLE IF EXISTS {name};")?;
                    }
                    let cols = if t.structure || t.data { self.table_columns(&t.rel)? } else { Vec::new() };
                    if t.structure {
                        match self.table_ddl(&t.rel)? {
                            Some(ddl) => writeln!(out, "{}", ddl.trim_end().trim_end_matches(';').to_string() + ";")?,
                            None => write_create(&mut out, &name, &cols)?,
                        }
                    }
                    if t.data {
                        let types: Vec<String> = cols.iter().map(|(_, ty)| ty.clone()).collect();
                        let out = std::cell::RefCell::new(&mut out);
                        let select = |q: &str| -> duckdb::Result<Result<u64>> {
                            let mut stmt = conn.prepare(&format!("SELECT COLUMNS(*)::VARCHAR FROM ({q})"))?;
                            let mut rows = stmt.query([])?;
                            Ok(write_inserts(&mut rows, &types, &name, *out.borrow_mut()))
                        };
                        let source = format!("FROM {}", t.rel.qualified());
                        total += if self.is_local() {
                            select(&source).map_err(|e| self.clean_error(e))??
                        } else {
                            self.remote_call(Lane::Query, &source, None, select)??
                        };
                    }
                    done.fetch_add(1, Relaxed);
                }
                out.finish()?;
            }
            TablesFormat::Csv { header, delimiter, null_as_empty, gzip } => {
                let qualify = tables.iter().any(|t| t.rel.schema != "main");
                for t in tables.iter().filter(|t| t.data) {
                    let path = if dest.is_dir() {
                        let stem = if qualify { format!("{}.{}", t.rel.schema, t.rel.name) } else { t.rel.name.clone() };
                        dest.join(format!("{}.{}", stem.replace('/', "_"), format.extension()))
                    } else {
                        dest.to_path_buf()
                    };
                    let options = format!(
                        "HEADER {header}, DELIMITER {}, NULLSTR {}{}",
                        sql_literal(&delimiter.to_string()),
                        sql_literal(if *null_as_empty { "" } else { "NULL" }),
                        if *gzip { ", COMPRESSION gzip" } else { "" }
                    );
                    let copy = |q: &str| {
                        conn.execute(
                            &format!("COPY ({q}) TO {} ({options})", sql_literal(&path.to_string_lossy())),
                            [],
                        )
                    };
                    let source = format!("FROM {}", t.rel.qualified());
                    total += if self.is_local() {
                        copy(&source).map_err(|e| self.clean_error(e))?
                    } else {
                        self.remote_call(Lane::Query, &source, None, copy)?
                    } as u64;
                    done.fetch_add(1, Relaxed);
                }
            }
        }
        Ok(total)
    }

    /// A table's columns and their types, in order.
    fn table_columns(&self, rel: &Relation) -> Result<Vec<(String, String)>> {
        Ok(self
            .meta_rows(&format!(
                "SELECT column_name, data_type FROM duckdb_columns() \
                 WHERE database_name = {} AND schema_name = {} AND table_name = {} ORDER BY column_index",
                sql_literal(&rel.database),
                sql_literal(&rel.schema),
                sql_literal(&rel.name)
            ))?
            .into_iter()
            .map(|r| (r[0].clone().unwrap_or_default(), r[1].clone().unwrap_or_default()))
            .collect())
    }

    /// The `CREATE TABLE` statement DuckDB keeps for a table (with its keys,
    /// defaults and checks), if the catalog has one.
    fn table_ddl(&self, rel: &Relation) -> Result<Option<String>> {
        Ok(self
            .meta_rows(&format!(
                "SELECT sql FROM duckdb_tables() \
                 WHERE database_name = {} AND schema_name = {} AND table_name = {}",
                sql_literal(&rel.database),
                sql_literal(&rel.schema),
                sql_literal(&rel.name)
            ))?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next().flatten())
            .filter(|sql| !sql.trim().is_empty()))
    }

    /// Load every non-internal relation on the server in a single round trip.
    pub fn catalog(&self) -> Result<Catalog> {
        let rows = self.meta_rows(
            "SELECT database_name, schema_name, table_name, 'table' AS kind, estimated_size, column_count \
               FROM duckdb_tables() WHERE NOT internal \
             UNION ALL \
             SELECT database_name, schema_name, view_name, 'view', NULL, column_count \
               FROM duckdb_views() WHERE NOT internal \
             ORDER BY 1, 2, 4, 3",
        )?;
        let mut catalog = Catalog::default();
        for r in rows {
            let get = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            catalog.relations.push(Relation {
                database: get(0),
                schema: get(1),
                name: get(2),
                is_view: get(3) == "view",
                estimated_rows: r.get(4).cloned().flatten().and_then(|s| s.parse().ok()),
                columns: r.get(5).cloned().flatten().and_then(|s| s.parse().ok()),
            });
        }
        // Separately, so databases without any tables still show up.
        catalog.databases = self
            .meta_rows(
                "SELECT database_name FROM duckdb_databases() \
                 WHERE NOT internal ORDER BY database_name",
            )?
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect();
        // Autocomplete vocabulary: columns, functions and reserved words, in
        // one round trip. Optional, so a server that can't answer still
        // gets a browsable schema.
        if let Ok(rows) = self.meta_rows(
            "SELECT 'c' AS kind, database_name, schema_name, table_name, column_name, \
                    data_type, column_index \
               FROM duckdb_columns() WHERE NOT internal \
             UNION ALL \
             SELECT DISTINCT 'f', NULL, NULL, NULL, function_name, function_type, NULL \
               FROM duckdb_functions() \
              WHERE function_type <> 'pragma' AND NOT starts_with(function_name, '__') \
             UNION ALL \
             SELECT 'k', NULL, NULL, NULL, keyword_name, NULL, NULL \
               FROM duckdb_keywords() WHERE keyword_category = 'reserved' \
             ORDER BY 1, 2, 3, 4, 7",
        ) {
            for r in rows {
                let get = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
                match get(0).as_str() {
                    "c" => catalog.columns.push(TableColumn {
                        database: get(1),
                        schema: get(2),
                        table: get(3),
                        name: get(4),
                        data_type: get(5),
                    }),
                    "f" => catalog.functions.push((get(4), get(5))),
                    _ => catalog.reserved.push(get(4)),
                }
            }
        }
        if let Some(row) = self
            .meta_rows("SELECT current_database(), current_schema()")?
            .into_iter()
            .next()
        {
            catalog.current_database = row.first().cloned().flatten();
            catalog.current_schema = row.get(1).cloned().flatten();
        }
        Ok(catalog)
    }
}

/// DuckDB ships TIMESTAMPTZ as UTC tagged with the named zone "UTC", which
/// Arrow can't format without chrono-tz. Retag as the equivalent fixed offset.
fn normalize_batch(batch: RecordBatch) -> RecordBatch {
    let needs =
        |t: &DataType| matches!(t, DataType::Timestamp(_, Some(tz)) if !tz.starts_with(['+', '-']));
    if !batch.schema().fields().iter().any(|f| needs(f.data_type())) {
        return batch;
    }
    let mut fields = Vec::new();
    let mut columns = Vec::new();
    for (field, col) in batch.schema().fields().iter().zip(batch.columns()) {
        match field.data_type() {
            DataType::Timestamp(unit, Some(_)) if needs(field.data_type()) => {
                let target = DataType::Timestamp(*unit, Some("+00:00".into()));
                match cast(col, &target) {
                    Ok(c) => {
                        fields.push(field.as_ref().clone().with_data_type(target));
                        columns.push(c);
                    }
                    Err(_) => {
                        fields.push(field.as_ref().clone());
                        columns.push(col.clone());
                    }
                }
            }
            _ => {
                fields.push(field.as_ref().clone());
                columns.push(col.clone());
            }
        }
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap_or(batch)
}

/// What an export writes.
#[derive(Debug, Clone)]
pub enum ExportFormat {
    Csv,
    /// `CREATE TABLE` plus `INSERT`s that recreate the rows as `table`.
    Sql { table: String },
}

/// Where an export's rows come from.
pub enum ExportRows<'a> {
    /// The rows already fetched.
    Loaded(&'a QueryResult),
    /// Run this read-only statement again, without the grid's row limit.
    Query { sql: &'a str, database: Option<&'a str> },
}

/// Whether `sql` is one statement that only reads, so re-running it for an
/// export can't change anything.
pub fn is_read_only_query(sql: &str) -> bool {
    let statements = split_statements(sql);
    let [statement] = statements.as_slice() else {
        return false;
    };
    let code = strip_comments(statement);
    let code = code.trim_start();
    if code.starts_with('(') {
        return true;
    }
    let word: String = code
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();
    matches!(
        word.as_str(),
        "SELECT" | "FROM" | "WITH" | "VALUES" | "TABLE" | "SHOW" | "DESCRIBE" | "SUMMARIZE" | "PIVOT"
            | "UNPIVOT"
    )
}

/// `CREATE TABLE` with the staged columns' types, then `INSERT`s of 500 rows.
/// Values are written as DuckDB's text for them, which it reads back into
/// the same type; numbers and booleans go unquoted.
fn write_sql(conn: &Connection, stage: &str, table: &str, path: &Path) -> Result<()> {
    let mut cols: Vec<(String, String)> = Vec::new();
    let mut stmt = conn.prepare(&format!("DESCRIBE {stage}"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        cols.push((row.get(0)?, row.get(1)?));
    }
    let types: Vec<String> = cols.iter().map(|(_, ty)| ty.clone()).collect();
    let table = quote_ident(table);
    let mut out = std::io::BufWriter::new(fs::File::create(path)?);
    writeln!(out, "-- Exported from DuckPlus")?;
    write_create(&mut out, &table, &cols)?;
    let mut stmt = conn.prepare(&format!("SELECT COLUMNS(*)::VARCHAR FROM {stage}"))?;
    write_inserts(&mut stmt.query([])?, &types, &table, &mut out)?;
    out.flush()?;
    Ok(())
}

/// `CREATE TABLE name (…)` from column names and types.
fn write_create(out: &mut dyn Write, name: &str, cols: &[(String, String)]) -> Result<()> {
    writeln!(out, "CREATE TABLE {name} (")?;
    for (i, (col, ty)) in cols.iter().enumerate() {
        let comma = if i + 1 < cols.len() { "," } else { "" };
        writeln!(out, "  {} {ty}{comma}", quote_ident(col))?;
    }
    writeln!(out, ");")?;
    Ok(())
}

/// `INSERT INTO name VALUES …` for `rows` (every column cast to VARCHAR), 500
/// rows a statement. Values are DuckDB's text for them, which it reads back
/// into the same type; numbers and booleans (per `types`) go unquoted.
fn write_inserts(
    rows: &mut duckdb::Rows,
    types: &[String],
    name: &str,
    out: &mut dyn Write,
) -> Result<u64> {
    let unquoted: Vec<bool> = types
        .iter()
        .map(|ty| {
            let ty = ty.to_ascii_uppercase();
            ty.starts_with("DECIMAL")
                || matches!(
                    ty.as_str(),
                    "BOOLEAN" | "TINYINT" | "SMALLINT" | "INTEGER" | "BIGINT" | "HUGEINT" | "UTINYINT"
                        | "USMALLINT" | "UINTEGER" | "UBIGINT" | "UHUGEINT" | "FLOAT" | "DOUBLE"
                )
        })
        .collect();
    let mut written = 0u64;
    let mut in_batch = 0;
    while let Some(row) = rows.next()? {
        if in_batch == 0 {
            write!(out, "\nINSERT INTO {name} VALUES\n  (")?;
        } else {
            write!(out, ",\n  (")?;
        }
        for (i, plain) in unquoted.iter().enumerate() {
            if i > 0 {
                write!(out, ", ")?;
            }
            match row.get::<_, Option<String>>(i)? {
                None => write!(out, "NULL")?,
                // inf and nan are text even in numeric columns.
                Some(v)
                    if *plain
                        && (v.parse::<f64>().is_ok_and(f64::is_finite) || v == "true" || v == "false") =>
                {
                    write!(out, "{v}")?
                }
                Some(v) => write!(out, "{}", sql_literal(&v))?,
            }
        }
        write!(out, ")")?;
        written += 1;
        in_batch += 1;
        if in_batch == 500 {
            write!(out, ";")?;
            in_batch = 0;
        }
    }
    if in_batch > 0 {
        write!(out, ";")?;
    }
    writeln!(out)?;
    Ok(written)
}

/// One table in a multi-table export, and what to write for it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableExport {
    pub rel: Relation,
    /// `CREATE TABLE` (SQL only).
    pub structure: bool,
    /// `DROP TABLE IF EXISTS` first (SQL only).
    pub drop: bool,
    pub data: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TablesFormat {
    /// One script with every selected table.
    Sql { gzip: bool },
    /// A file per table.
    Csv { header: bool, delimiter: char, null_as_empty: bool, gzip: bool },
}

impl TablesFormat {
    /// File extension for this format's output.
    pub fn extension(&self) -> &'static str {
        match self {
            Self::Sql { gzip: false } => "sql",
            Self::Sql { gzip: true } => "sql.gz",
            Self::Csv { gzip: false, .. } => "csv",
            Self::Csv { gzip: true, .. } => "csv.gz",
        }
    }
}

/// A plain or gzipped output file.
enum Output {
    Plain(std::io::BufWriter<fs::File>),
    Gzip(flate2::write::GzEncoder<std::io::BufWriter<fs::File>>),
}

impl Output {
    fn create(path: &Path, gzip: bool) -> Result<Self> {
        let file = std::io::BufWriter::new(fs::File::create(path)?);
        Ok(if gzip {
            Self::Gzip(flate2::write::GzEncoder::new(file, flate2::Compression::default()))
        } else {
            Self::Plain(file)
        })
    }

    fn finish(self) -> Result<()> {
        match self {
            Self::Plain(mut f) => f.flush()?,
            Self::Gzip(gz) => gz.finish()?.flush()?,
        }
        Ok(())
    }
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(f) => f.write(buf),
            Self::Gzip(gz) => gz.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(f) => f.flush(),
            Self::Gzip(gz) => gz.flush(),
        }
    }
}

/// The name an exported script uses for `rel`: no database, and no schema
/// when it's `main`, so the script loads into whatever database runs it.
fn portable_name(rel: &Relation) -> String {
    if rel.schema == "main" {
        quote_ident(&rel.name)
    } else {
        format!("{}.{}", quote_ident(&rel.schema), quote_ident(&rel.name))
    }
}

/// Live progress of one CSV import, shared with the UI.
#[derive(Default)]
pub struct ImportProgress {
    /// Rows written so far.
    pub done: AtomicU64,
    /// Rows in the file; 0 while it's still being read.
    pub total: AtomicU64,
    /// Set to stop the import before its next chunk.
    pub cancelled: AtomicBool,
}

impl ImportProgress {
    /// 0.0–1.0, or `None` while the file is still being read.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Relaxed);
        (total > 0).then(|| self.done.load(Relaxed) as f32 / total as f32)
    }
}

/// Where an imported file lands; `database: None` is the default database.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportTarget {
    pub database: Option<String>,
    pub schema: String,
    pub table: String,
}

impl QuackClient {
    fn clean_error(&self, e: duckdb::Error) -> anyhow::Error {
        if self.is_local() {
            // Local errors don't carry a token, and their LINE context is useful.
            return anyhow!(e.to_string());
        }
        clean_quack_error(e)
    }
}

type Collected = (
    Arc<Schema>,
    Vec<RecordBatch>,
    Vec<usize>,
    usize,
    bool,
);

/// Run `sql` and keep up to `max_rows` rows as Arrow batches: (schema,
/// batches, each batch's first row, row count, whether rows were left over).
fn collect_arrow(conn: &Connection, sql: &str, max_rows: usize) -> duckdb::Result<Collected> {
    let mut stmt = conn.prepare(sql)?;
    let arrow = stmt.query_arrow([])?;
    let schema = arrow.get_schema();
    let mut batches = Vec::new();
    let mut offsets = Vec::new();
    let mut total = 0usize;
    let mut truncated = false;
    for batch in arrow {
        if total >= max_rows {
            truncated = true;
            break;
        }
        let take = (max_rows - total).min(batch.num_rows());
        let batch = if take < batch.num_rows() {
            truncated = true;
            batch.slice(0, take)
        } else {
            batch
        };
        if batch.num_rows() == 0 {
            continue;
        }
        let batch = normalize_batch(batch);
        offsets.push(total);
        total += batch.num_rows();
        batches.push(batch);
    }
    Ok((schema, batches, offsets, total, truncated))
}

/// Split a script into statements on `;`, ignoring semicolons inside quotes,
/// dollar-quoted strings and comments. Empty statements are dropped.
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = sql.chars().peekable();
    let flush = |current: &mut String, out: &mut Vec<String>| {
        let has_code = strip_comments(current).trim().len() > 0;
        if has_code {
            out.push(current.trim().to_string());
        }
        current.clear();
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                current.push(c);
                while let Some(n) = chars.next() {
                    current.push(n);
                    if n == c {
                        // A doubled quote is an escape, not the end.
                        if chars.peek() == Some(&c) {
                            current.push(chars.next().unwrap());
                        } else {
                            break;
                        }
                    }
                }
            }
            '$' if chars.peek() == Some(&'$') => {
                current.push_str("$$");
                chars.next();
                while let Some(n) = chars.next() {
                    current.push(n);
                    if n == '$' && chars.peek() == Some(&'$') {
                        current.push(chars.next().unwrap());
                        break;
                    }
                }
            }
            '-' if chars.peek() == Some(&'-') => {
                current.push(c);
                for n in chars.by_ref() {
                    current.push(n);
                    if n == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                current.push(c);
                current.push(chars.next().unwrap());
                let mut prev = ' ';
                for n in chars.by_ref() {
                    current.push(n);
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
            }
            ';' => flush(&mut current, &mut out),
            _ => current.push(c),
        }
    }
    flush(&mut current, &mut out);
    out
}

/// Drop `--` line comments and `/* */` block comments (quote-unaware; only
/// used to tell whether a split-off piece has any code in it).
fn strip_comments(sql: &str) -> String {
    let mut out = String::new();
    let mut rest = sql;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix("--") {
            rest = r.find('\n').map_or("", |i| &r[i..]);
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.find("*/").map_or("", |i| &r[i + 2..]);
        } else {
            let c = rest.chars().next().unwrap();
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

fn clean_quack_error(e: duckdb::Error) -> anyhow::Error {
    // quack_query errors echo the whole wrapped statement ("LINE 1: SELECT * FROM quack_query(...")
    // which leaks the token into the UI; keep only the meaningful first part.
    let msg = e.to_string();
    let msg = msg.split("\n\nLINE ").next().unwrap_or(&msg).trim();
    let msg = msg
        .strip_prefix("IO Error: Failed to send message: ")
        .unwrap_or(msg);
    anyhow!(msg.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub numeric: bool,
}

pub struct QueryResult {
    pub columns: Vec<Column>,
    pub batches: Vec<RecordBatch>,
    pub offsets: Vec<usize>,
    pub rows: usize,
    pub truncated: bool,
    pub elapsed: Duration,
}

impl QueryResult {
    fn locate(&self, row: usize) -> Option<(&RecordBatch, usize)> {
        if row >= self.rows {
            return None;
        }
        let ix = self.offsets.partition_point(|&o| o <= row) - 1;
        Some((&self.batches[ix], row - self.offsets[ix]))
    }

    /// Format one cell. `None` means SQL NULL.
    pub fn cell(&self, row: usize, col: usize) -> Option<String> {
        let (batch, local) = self.locate(row)?;
        let array = batch.column(col);
        if array.is_null(local) {
            return None;
        }
        let opts = FormatOptions::default()
            .with_display_error(true)
            .with_timestamp_format(Some("%Y-%m-%d %H:%M:%S%.f"))
            .with_timestamp_tz_format(Some("%Y-%m-%d %H:%M:%S%.f%:z"));
        let fmt = ArrayFormatter::try_new(array.as_ref(), &opts).ok()?;
        Some(fmt.value(local).to_string())
    }

    /// Row order sorted by one column (NULLs last), for sorting in place.
    pub fn sorted_order(&self, col: usize, descending: bool) -> Vec<usize> {
        let arrays: Vec<&dyn Array> = self
            .batches
            .iter()
            .map(|b| b.column(col).as_ref())
            .collect();
        let options = SortOptions {
            descending,
            nulls_first: false,
        };
        concat(&arrays)
            .and_then(|all| sort_to_indices(&all, Some(options), None))
            .map(|ix| ix.values().iter().map(|&i| i as usize).collect())
            .unwrap_or_else(|_| (0..self.rows).collect())
    }

    /// CSV (RFC 4180 quoting) of the given rows and columns, with a header
    /// line. NULL becomes an empty field.
    pub fn to_csv(&self, rows: impl IntoIterator<Item = usize>, cols: &[usize]) -> String {
        fn field(s: &str) -> String {
            if s.contains([',', '"', '\n', '\r']) {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s.to_string()
            }
        }
        let mut out = cols
            .iter()
            .map(|&c| field(&self.columns[c].name))
            .collect::<Vec<_>>()
            .join(",");
        for r in rows.into_iter().filter(|&r| r < self.rows) {
            out.push('\n');
            let line = cols
                .iter()
                .map(|&c| self.cell(r, c).map(|v| field(&v)).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(",");
            out.push_str(&line);
        }
        out
    }

    /// Tab-separated dump for the clipboard.
    pub fn to_tsv(&self) -> String {
        let mut out = self
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join("\t");
        for r in 0..self.rows {
            out.push('\n');
            let line = (0..self.columns.len())
                .map(|c| self.cell(r, c).unwrap_or_else(|| "NULL".into()))
                .collect::<Vec<_>>()
                .join("\t");
            out.push_str(&line);
        }
        out
    }
}

/// How a table's rows are identified for editing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// A declared PRIMARY KEY.
    Primary,
    /// A declared UNIQUE constraint.
    Unique,
    /// A column the user (or a guess like `id`) picked; uniqueness is only
    /// enforced per save, by checking each update hits exactly one row.
    Column,
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub relations: Vec<Relation>,
    pub databases: Vec<String>,
    /// Where unqualified names resolve (without a focused database).
    pub current_database: Option<String>,
    pub current_schema: Option<String>,
    /// Every relation's columns, grouped by relation in column order.
    pub columns: Vec<TableColumn>,
    /// (name, function_type) for each function and macro.
    pub functions: Vec<(String, String)>,
    /// Reserved keywords, which must be quoted to be used as names.
    pub reserved: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct TableColumn {
    pub database: String,
    pub schema: String,
    pub table: String,
    pub name: String,
    pub data_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Relation {
    pub database: String,
    pub schema: String,
    pub name: String,
    pub is_view: bool,
    pub estimated_rows: Option<u64>,
    pub columns: Option<u64>,
}

impl Relation {
    pub fn qualified(&self) -> String {
        format!(
            "{}.{}.{}",
            quote_ident(&self.database),
            quote_ident(&self.schema),
            quote_ident(&self.name)
        )
    }
}

fn is_numeric(t: &DataType) -> bool {
    use DataType::*;
    matches!(
        t,
        Int8 | Int16
            | Int32
            | Int64
            | UInt8
            | UInt16
            | UInt32
            | UInt64
            | Float16
            | Float32
            | Float64
            | Decimal128(..)
            | Decimal256(..)
    )
}

/// Map the Arrow type DuckDB hands us back to the DuckDB type name users know.
fn duck_type_name(t: &DataType) -> String {
    use DataType::*;
    match t {
        Boolean => "BOOLEAN".into(),
        Int8 => "TINYINT".into(),
        Int16 => "SMALLINT".into(),
        Int32 => "INTEGER".into(),
        Int64 => "BIGINT".into(),
        UInt8 => "UTINYINT".into(),
        UInt16 => "USMALLINT".into(),
        UInt32 => "UINTEGER".into(),
        UInt64 => "UBIGINT".into(),
        Float16 | Float32 => "FLOAT".into(),
        Float64 => "DOUBLE".into(),
        Decimal128(p, s) | Decimal256(p, s) => format!("DECIMAL({p},{s})"),
        Utf8 | LargeUtf8 | Utf8View => "VARCHAR".into(),
        Binary | LargeBinary | BinaryView => "BLOB".into(),
        FixedSizeBinary(16) => "UUID".into(),
        FixedSizeBinary(_) => "BLOB".into(),
        Date32 | Date64 => "DATE".into(),
        Time32(_) | Time64(_) => "TIME".into(),
        Timestamp(_, Some(_)) => "TIMESTAMPTZ".into(),
        Timestamp(_, None) => "TIMESTAMP".into(),
        Interval(_) | Duration(_) => "INTERVAL".into(),
        List(f) | LargeList(f) | ListView(f) | LargeListView(f) => {
            format!("{}[]", duck_type_name(f.data_type()))
        }
        FixedSizeList(f, n) => format!("{}[{n}]", duck_type_name(f.data_type())),
        Struct(_) => "STRUCT".into(),
        Map(..) => "MAP".into(),
        Union(..) => "UNION".into(),
        Dictionary(_, v) => duck_type_name(v),
        Null => "NULL".into(),
        other => format!("{other}").to_uppercase(),
    }
}

