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
use duckdb::vtab::arrow::{ArrowBatchRegistration, ArrowVTab};
use duckdb::{AccessMode, Config, Connection, InterruptHandle};
use serde::{Deserialize, Serialize};

/// DuckDB 1.x servers, reached through the `duckplus-quack1` helper process.
#[path = "quack_v1.rs"]
mod v1;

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
    /// `Some` when the server runs DuckDB 1.x: calls go through the helper
    /// process instead of the embedded 2.x engine (whose quack extension
    /// cannot talk to 1.x servers). `remote` is `None` then; the embedded
    /// connections below only stage grid exports.
    v1: Option<v1::Session>,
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
    /// Connect to a Quack server: the embedded 2.x engine first, and when the
    /// server turns out to run DuckDB 1.x (whose protocol is incompatible),
    /// the `duckplus-quack1` helper instead.
    pub fn connect(endpoint: &str, token: &str, tls: TlsMode) -> Result<(Self, ServerInfo)> {
        match Self::connect_native(endpoint, token, tls) {
            Err(e) if is_v1_server_error(&e) => Self::connect_v1(endpoint, token, tls)
                .map_err(|helper| anyhow!("{e}\n\nDuckDB 1.x helper: {helper:#}")),
            other => other,
        }
    }

    /// Spin up the local engine, load Quack and verify the endpoint + token.
    fn connect_native(endpoint: &str, token: &str, tls: TlsMode) -> Result<(Self, ServerInfo)> {
        let conn = Connection::open_in_memory().context("failed to start embedded DuckDB")?;
        conn.execute_batch("INSTALL quack; LOAD quack;")
            .context("failed to load the quack extension")?;
        let meta = conn.try_clone()?;
        let client = Self {
            inner: Arc::new(Inner {
                remote: Some(Remote::new(endpoint, token, tls)),
                v1: None,
                base: Mutex::new(conn),
                meta: Mutex::new(meta),
                running: Mutex::new(None),
            }),
        };
        let info = client.ping()?;
        client.warm_query_lane();
        Ok((client, info))
    }

    /// Connect through the DuckDB 1.x helper process. The embedded engine
    /// still opens (plain, no quack): it stages already-loaded rows for
    /// exports.
    fn connect_v1(endpoint: &str, token: &str, tls: TlsMode) -> Result<(Self, ServerInfo)> {
        let (session, info) = v1::Session::connect(endpoint, token, tls)?;
        let conn = Connection::open_in_memory().context("failed to start embedded DuckDB")?;
        let meta = conn.try_clone()?;
        let client = Self {
            inner: Arc::new(Inner {
                remote: None,
                v1: Some(session),
                base: Mutex::new(conn),
                meta: Mutex::new(meta),
                running: Mutex::new(None),
            }),
        };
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
                        v1: None,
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
        self.inner.remote.is_none() && self.inner.v1.is_none()
    }

    /// A second handle on the same database with its own connections, so its
    /// queries (and cancels) never interfere with this one's.
    pub fn fork(&self) -> Result<Self> {
        if let Some(v1) = &self.inner.v1 {
            let session = v1.fork()?;
            let conn = Connection::open_in_memory().context("failed to start embedded DuckDB")?;
            let meta = conn.try_clone()?;
            return Ok(Self {
                inner: Arc::new(Inner {
                    remote: None,
                    v1: Some(session),
                    base: Mutex::new(conn),
                    meta: Mutex::new(meta),
                    running: Mutex::new(None),
                }),
            });
        }
        let base = self.inner.base.lock().unwrap().try_clone()?;
        let meta = base.try_clone()?;
        Ok(Self {
            inner: Arc::new(Inner {
                remote: self.inner.remote.as_ref().map(|r| {
                    let fresh = Remote::new(&r.endpoint, &r.token, r.tls);
                    fresh.attach_ok.store(r.attach_ok.load(Relaxed), Relaxed);
                    fresh
                }),
                v1: None,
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
        if let Some(v1) = &self.inner.v1 {
            return v1.run(sql, max_rows, database);
        }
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
        if let Some(v1) = &self.inner.v1 {
            v1.cancel();
            return;
        }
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
        if let Some(v1) = &self.inner.v1 {
            return v1.meta_rows(sql);
        }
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
        if let Some(v1) = &self.inner.v1 {
            return v1.execute_transaction(statements);
        }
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
        if let Some(v1) = &self.inner.v1 {
            return v1.import_csv(path, target, progress);
        }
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
        // Re-running a query on a 1.x server happens in the helper (which
        // also writes the file); rows already loaded stage in the embedded
        // engine as usual.
        if let (Some(v1), ExportRows::Query { sql, database }) = (&self.inner.v1, &rows) {
            return v1.export_query(sql, *database, format, path);
        }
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
                            format!("CREATE TEMP TABLE {stage} AS SELECT * FROM arrow(?)")
                        } else {
                            format!("INSERT INTO {stage} SELECT * FROM arrow(?)")
                        };
                        // Holds the batch for arrow() until the statement has run.
                        let registration = ArrowBatchRegistration::new(batch.clone());
                        conn.prepare(&sql)?.execute([&registration])?;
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
        if let Some(v1) = &self.inner.v1 {
            return v1.export_tables(tables, format, dest, done);
        }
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
    // Quack's wire format is incompatible between DuckDB 1.x and 2.x in both
    // directions, and a 1.x server answers a 2.x client's first request with a
    // bare 500. Say what that means instead of echoing the status line.
    if msg.contains("HTTP 500") && msg.contains("/quack") {
        return anyhow!(
            "{msg}\n\nThe server is probably running DuckDB 1.x, which the embedded DuckDB 2.x \
             cannot talk to; DuckPlus normally switches to its DuckDB 1.x helper for such servers."
        );
    }
    anyhow!(msg.to_string())
}

/// Whether a connect error looks like a DuckDB 1.x server answering a 2.x
/// client: its deserializer rejects the hello outright, as a bare HTTP 500.
fn is_v1_server_error(e: &anyhow::Error) -> bool {
    let msg = format!("{e:#}");
    msg.contains("HTTP 500") && msg.contains("/quack")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub numeric: bool,
}

pub struct QueryResult {
    pub columns: Vec<Column>,
    batches: Vec<RecordBatch>,
    offsets: Vec<usize>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints() {
        assert_eq!(normalize_endpoint("localhost"), "quack:localhost");
        assert_eq!(normalize_endpoint("quack:db.io:9494"), "quack:db.io:9494");
        assert_eq!(normalize_endpoint("https://db.io/"), "quack:db.io");
        assert_eq!(
            normalize_endpoint("  http://db.io:1234/quack "),
            "quack:db.io:1234"
        );
    }

    /// Runs against a live server: DUCKPLUS_TEST_TOKEN=secret cargo test -- --ignored
    #[test]
    #[ignore]
    fn live_roundtrip() {
        let token = std::env::var("DUCKPLUS_TEST_TOKEN").unwrap();
        let endpoint =
            std::env::var("DUCKPLUS_TEST_ENDPOINT").unwrap_or_else(|_| "localhost".into());
        let (client, info) = QuackClient::connect(&endpoint, &token, TlsMode::Auto).unwrap();
        assert!(info.version.starts_with('v'));
        let r = client
            .run(
                "SELECT range AS i, 'it''s' AS s, [1,2] AS l FROM range(5000)",
                1200,
                None,
            )
            .unwrap();
        assert_eq!(r.rows, 1200);
        assert!(r.truncated);
        assert_eq!(r.cell(1100, 0).as_deref(), Some("1100"));
        assert_eq!(r.cell(0, 1).as_deref(), Some("it's"));
        assert_eq!(r.columns[2].type_name, "INTEGER[]");
        let ts = client
            .run("SELECT TIMESTAMPTZ '2024-01-01 10:00:00+00' AS t", 1, None)
            .unwrap();
        assert_eq!(ts.columns[0].type_name, "TIMESTAMPTZ");
        assert_eq!(ts.cell(0, 0).as_deref(), Some("2024-01-01 10:00:00+00:00"));
        let cat = client.catalog().unwrap();
        assert!(!cat.relations.is_empty());
        // The autocomplete vocabulary loads over Quack too.
        assert!(!cat.columns.is_empty());
        assert!(cat.functions.iter().any(|(f, _)| f == "count"));
        assert!(cat.reserved.iter().any(|k| k == "select"));
        // A slow query in flight must not block the next one.
        let c2 = client.clone();
        let slow = std::thread::spawn(move || {
            c2.run(
                "SELECT sum(a.range * b.range) FROM range(40000) a, range(40000) b",
                10,
                None,
            )
        });
        std::thread::sleep(Duration::from_millis(200));
        client.cancel();
        let started = Instant::now();
        let quick = client.run("SELECT 42", 10, None).unwrap();
        assert_eq!(quick.cell(0, 0).as_deref(), Some("42"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        let _ = slow.join();

        let err = client.run("SELEC 1", 10, None).err().unwrap().to_string();
        assert!(!err.contains(&token), "{err}");
    }
}

#[cfg(test)]
mod split_tests {
    use super::split_statements;

    #[test]
    fn splits_on_top_level_semicolons() {
        let sql = "CREATE TABLE t(a TEXT); -- note; here\nINSERT INTO t VALUES ('a;b'), (\"x\"\";\");\n/* ; */ SELECT $$;$$;\n-- trailing";
        assert_eq!(
            split_statements(sql),
            vec![
                "CREATE TABLE t(a TEXT)",
                "-- note; here\nINSERT INTO t VALUES ('a;b'), (\"x\"\";\")",
                "/* ; */ SELECT $$;$$",
            ]
        );
    }

    #[test]
    fn single_statement_without_semicolon() {
        assert_eq!(split_statements("SELECT 1"), vec!["SELECT 1"]);
        assert!(split_statements("  -- nothing\n").is_empty());
    }
}

#[cfg(test)]
mod local_tests {
    use super::QuackClient;

    #[test]
    fn local_file_roundtrip() {
        let path = std::env::temp_dir().join(format!("duckplus-{}.duckdb", uuid::Uuid::new_v4()));
        duckdb::Connection::open(&path).unwrap();

        let (client, info) = QuackClient::connect_local(&path, false).unwrap();
        assert!(client.is_local());
        assert!(!info.version.is_empty());

        // Scripts run every statement and show the last one's result.
        let r = client
            .run("CREATE TABLE t AS SELECT 1 AS a; INSERT INTO t VALUES (2); SELECT * FROM t ORDER BY a", 100, None)
            .unwrap();
        assert_eq!(r.rows, 2);
        assert_eq!(client.catalog().unwrap().relations[0].name, "t");

        // A second open of the same file shares the database instead of
        // tripping over its lock.
        let (again, _) = QuackClient::connect_local(&path, false).unwrap();
        assert_eq!(
            again.run("SELECT count(*) FROM t", 10, None).unwrap().rows,
            1
        );

        drop((client, again));
        let (ro, _) = QuackClient::connect_local(&path, true).unwrap();
        assert!(ro.run("INSERT INTO t VALUES (3)", 10, None).is_err());
        drop(ro);
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod editing_tests {
    use super::{QuackClient, Relation};

    #[test]
    fn primary_key_transactions_sort_and_focus() {
        let path = std::env::temp_dir().join(format!("duckplus-{}.duckdb", uuid::Uuid::new_v4()));
        let (client, _) = QuackClient::connect_local(&path, false).unwrap_or_else(|_| {
            duckdb::Connection::open(&path).unwrap();
            QuackClient::connect_local(&path, false).unwrap()
        });
        client
            .run(
                "CREATE TABLE users(id INT PRIMARY KEY, name TEXT, age INT); \
                 INSERT INTO users VALUES (1, 'ada', 36), (2, 'grace', NULL), (3, 'alan', 41); \
                 SELECT 1",
                10,
                None,
            )
            .unwrap();

        let catalog = client.catalog().unwrap();
        let rel: Relation = catalog
            .relations
            .into_iter()
            .find(|r| r.name == "users")
            .unwrap();
        assert_eq!(
            client.declared_key(&rel).unwrap(),
            Some((super::KeyKind::Primary, vec!["id".to_string()]))
        );
        assert!(!catalog.databases.is_empty());

        // A failing statement rolls back the ones before it.
        let bad = client.execute_transaction(&[
            format!("UPDATE {} SET name = 'ADA' WHERE id = '1'", rel.qualified()),
            format!(
                "UPDATE {} SET age = 'not a number' WHERE id = '2'",
                rel.qualified()
            ),
        ]);
        assert!(bad.is_err());
        let r = client
            .run("SELECT name FROM users WHERE id = 1", 10, None)
            .unwrap();
        assert_eq!(r.cell(0, 0).as_deref(), Some("ada"));

        client
            .execute_transaction(&[
                format!(
                    "UPDATE {} SET name = 'ADA', age = '37' WHERE id = '1'",
                    rel.qualified()
                ),
                format!("UPDATE {} SET age = NULL WHERE id = '3'", rel.qualified()),
            ])
            .unwrap();
        let r = client
            .run("SELECT name, age FROM users ORDER BY id", 10, None)
            .unwrap();
        assert_eq!(r.cell(0, 0).as_deref(), Some("ADA"));
        assert_eq!(r.cell(0, 1).as_deref(), Some("37"));
        assert_eq!(r.cell(2, 1), None);

        // No declared key; a guessed `id` with a duplicate. The per-row
        // guard (as the workspace builds it) must abort the whole save.
        client
            .run(
                "CREATE TABLE nokey(id INT, name TEXT); \
                 INSERT INTO nokey VALUES (1, 'a'), (5, 'b'), (5, 'c'); SELECT 1",
                10,
                None,
            )
            .unwrap();
        let catalog = client.catalog().unwrap();
        let nokey = catalog
            .relations
            .iter()
            .find(|r| r.name == "nokey")
            .unwrap();
        assert_eq!(client.declared_key(nokey).unwrap(), None);
        let guarded = |filter: &str, set: &str| {
            vec![
                format!(
                    "SELECT CASE WHEN count(*) <> 1 THEN error({} || count(*) || ' rows, nothing was saved') END FROM {} WHERE {filter}",
                    super::sql_literal(&format!("Expected 1 row where {filter}, found ")),
                    nokey.qualified()
                ),
                format!("UPDATE {} SET {set} WHERE {filter}", nokey.qualified()),
            ]
        };
        let mut statements = guarded("\"id\" = '1'", "name = 'A'");
        statements.extend(guarded("\"id\" = '5'", "name = 'X'"));
        let err = client
            .execute_transaction(&statements)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Expected 1 row"), "{err}");
        let r = client
            .run("SELECT name FROM nokey ORDER BY id, name", 10, None)
            .unwrap();
        assert_eq!(r.cell(0, 0).as_deref(), Some("a"), "rolled back");
        assert!(
            client
                .execute_transaction(&guarded("\"id\" = '1'", "name = 'A'"))
                .is_ok()
        );

        // In-place sort: descending by name, NULLs last.
        let r = client.run("SELECT name, age FROM users", 10, None).unwrap();
        let order = r.sorted_order(1, true);
        assert_eq!(r.cell(order[0], 1).as_deref(), Some("37"));
        assert_eq!(r.cell(order[2], 1), None);

        // Focused database: unqualified names resolve against it.
        let db = rel.database.clone();
        let r = client
            .run("SELECT count(*) FROM main.users", 10, Some(&db))
            .unwrap();
        assert_eq!(r.cell(0, 0).as_deref(), Some("3"));

        drop(client);
        let _ = std::fs::remove_file(&path);
    }
}

/// Against a local Quack server:
/// DUCKPLUS_QUACK=quack:localhost:9595 DUCKPLUS_TOKEN=sekret cargo test quack_editing -- --ignored --nocapture
#[cfg(test)]
mod quack_editing_tests {
    use super::{QuackClient, TlsMode};

    #[test]
    #[ignore]
    fn quack_editing() {
        let endpoint = std::env::var("DUCKPLUS_QUACK").unwrap();
        let token = std::env::var("DUCKPLUS_TOKEN").unwrap();
        let (client, _) = QuackClient::connect(&endpoint, &token, TlsMode::Auto).unwrap();
        let catalog = client.catalog().unwrap();
        println!("databases: {:?}", catalog.databases);
        for rel in &catalog.relations {
            println!(
                "{} -> key {:?}",
                rel.qualified(),
                client.declared_key(rel).map_err(|e| e.to_string())
            );
        }
        let rel = catalog
            .relations
            .iter()
            .find(|r| r.name == "people")
            .unwrap();
        let tx = client.execute_transaction(&[format!(
            "UPDATE {} SET city = 'paris' WHERE \"id\" = '1'",
            rel.qualified()
        )]);
        println!("transaction: {:?}", tx.as_ref().map_err(|e| e.to_string()));
        let r = client.run(
            "SELECT city FROM people WHERE id = 1",
            10,
            Some(&rel.database),
        );
        let nokey = catalog
            .relations
            .iter()
            .find(|r| r.name == "nokey")
            .unwrap();
        println!(
            "nokey declared key: {:?}",
            client.declared_key(nokey).map_err(|e| e.to_string())
        );
        let guarded = |filter: &str, set: &str| {
            vec![
                format!(
                    "SELECT CASE WHEN count(*) <> 1 THEN error({} || count(*) || ' rows, nothing was saved') END FROM {} WHERE {filter}",
                    super::sql_literal(&format!("Expected 1 row where {filter}, found ")),
                    nokey.qualified()
                ),
                format!("UPDATE {} SET {set} WHERE {filter}", nokey.qualified()),
            ]
        };
        let mut statements = guarded("\"id\" = '1'", "name = 'A'");
        statements.extend(guarded("\"id\" = '5'", "name = 'X'"));
        println!(
            "guarded dup save: {:?}",
            client
                .execute_transaction(&statements)
                .map_err(|e| e.to_string())
        );
        let after = client
            .run("SELECT name FROM nokey ORDER BY id, name", 10, None)
            .unwrap();
        println!(
            "nokey after failed save: {:?}",
            (0..3).map(|i| after.cell(i, 0)).collect::<Vec<_>>()
        );
        println!(
            "guarded ok save: {:?}",
            client
                .execute_transaction(&guarded("\"id\" = '1'", "name = 'A'"))
                .map_err(|e| e.to_string())
        );
        let after = client
            .run("SELECT name FROM nokey ORDER BY id, name", 10, None)
            .unwrap();
        println!(
            "nokey after good save: {:?}",
            (0..3).map(|i| after.cell(i, 0)).collect::<Vec<_>>()
        );
        println!(
            "after (with USE): {:?}",
            r.map(|r| r.cell(0, 0)).map_err(|e| e.to_string())
        );
    }
}

/// Needs a Quack server with a `lake` database attached (see
/// `quack_editing`) and `DUCKPLUS_CSV` pointing at a CSV file.
#[cfg(test)]
mod quack_import_tests {
    use super::{ImportProgress, ImportTarget, QuackClient, TlsMode};
    use std::sync::atomic::Ordering::Relaxed;

    fn target(database: Option<&str>, table: &str) -> ImportTarget {
        ImportTarget {
            database: database.map(str::to_string),
            schema: "main".into(),
            table: table.into(),
        }
    }

    #[test]
    fn local_import() {
        let dir = std::env::temp_dir().join(format!("duckplus-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let csv = dir.join("people.csv");
        std::fs::write(&csv, "id,name,born\n1,ada,1815-12-10\n2,alan,1912-06-23\n").unwrap();
        let db = dir.join("x.duckdb");
        duckdb::Connection::open(&db).unwrap();
        let (client, _) = QuackClient::connect_local(&db, false).unwrap();
        client.run("CREATE SCHEMA staging", 1, None).unwrap();
        let t = ImportTarget { database: None, schema: "staging".into(), table: "people".into() };
        let progress = ImportProgress::default();
        assert_eq!(client.import_csv(&csv, &t, &progress).unwrap(), 2);
        assert_eq!(progress.fraction(), Some(1.0));
        let rows = client
            .meta_rows("SELECT typeof(born), count(*) FROM staging.people GROUP BY ALL")
            .unwrap();
        assert_eq!(rows, vec![vec![Some("DATE".into()), Some("2".into())]]);
        drop(client);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    #[ignore]
    fn quack_import() {
        let endpoint = std::env::var("DUCKPLUS_QUACK").unwrap();
        let token = std::env::var("DUCKPLUS_TOKEN").unwrap();
        let csv = std::path::PathBuf::from(std::env::var("DUCKPLUS_CSV").unwrap());
        let (client, _) = QuackClient::connect(&endpoint, &token, TlsMode::Auto).unwrap();
        let suffix = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        let (a, b) = (format!("imp_a_{suffix}"), format!("imp_b_{suffix}"));

        // Two files at once, one into another database.
        std::thread::scope(|s| {
            let jobs = [(None, a.as_str()), (Some("lake"), b.as_str())].map(|(db, name)| {
                let (client, csv) = (client.clone(), csv.clone());
                s.spawn(move || {
                    let progress = ImportProgress::default();
                    let rows = client.import_csv(&csv, &target(db, name), &progress).unwrap();
                    assert_eq!(progress.fraction(), Some(1.0));
                    rows
                })
            });
            for job in jobs {
                assert!(job.join().unwrap() > 0);
            }
        });
        let count = |sql: &str| client.meta_rows(sql).unwrap()[0][0].clone().unwrap();
        println!("default: {}", count(&format!("SELECT count(*) FROM main.{a}")));
        println!("lake: {}", count(&format!("SELECT count(*) FROM lake.main.{b}")));
        assert_eq!(
            count(&format!("SELECT count(*) FROM duckdb_tables() WHERE table_name LIKE '__duckplus_import_%'")),
            "0"
        );

        let err = client
            .import_csv(&csv, &target(None, &a), &ImportProgress::default())
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");

        let cancelled = ImportProgress::default();
        cancelled.cancelled.store(true, Relaxed);
        let c = format!("imp_c_{suffix}");
        assert!(client.import_csv(&csv, &target(None, &c), &cancelled).is_err());
        assert_eq!(
            count(&format!("SELECT count(*) FROM duckdb_tables() WHERE table_name = '{c}'")),
            "0"
        );
    }
}

/// Session behavior against a live server:
/// DUCKPLUS_QUACK=quack:localhost:9598 DUCKPLUS_TOKEN=… cargo test quack_sessions -- --ignored --nocapture
#[cfg(test)]
mod quack_session_tests {
    use super::{
        ExportFormat, ExportRows, ImportProgress, ImportTarget, KeyKind, QuackClient, TableExport,
        TablesFormat, TlsMode, quote_ident,
    };
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::{Duration, Instant};

    fn client() -> QuackClient {
        let endpoint = std::env::var("DUCKPLUS_QUACK").unwrap();
        let token = std::env::var("DUCKPLUS_TOKEN").unwrap();
        QuackClient::connect(&endpoint, &token, TlsMode::Auto).unwrap().0
    }

    fn one(client: &QuackClient, sql: &str, db: Option<&str>) -> String {
        let r = client.run(sql, 10, db).unwrap();
        r.cell(0, 0).unwrap_or_default()
    }

    #[test]
    #[ignore]
    fn quack_sessions() {
        let client = client();
        std::thread::sleep(Duration::from_millis(300)); // let the query lane warm up

        // State sticks between runs, like a normal connection.
        one(&client, "CREATE OR REPLACE TEMP TABLE t AS SELECT 42 AS x; SELECT 1", None);
        assert_eq!(one(&client, "SELECT x FROM t", None), "42");

        // USE follows the database picker, and "All databases" goes back.
        let default = one(&client, "SELECT current_database()", None);
        one(&client, "ATTACH IF NOT EXISTS ':memory:' AS side; SELECT 1", None);
        assert_eq!(one(&client, "SELECT current_database()", Some("side")), "side");
        assert_eq!(one(&client, "SELECT current_database()", None), default);

        // Schema lookups don't wait behind a long query.
        let slow = {
            let c = client.clone();
            std::thread::spawn(move || c.run("SELECT count(*) FROM range(2000000000) t(i) WHERE i % 7 = 3", 1, None))
        };
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        client.meta_rows("SELECT 1").unwrap();
        println!("meta during long query: {:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_millis(500));

        // Cancel frees the next query even though the server keeps going.
        client.cancel();
        let t = Instant::now();
        assert_eq!(one(&client, "SELECT 7", None), "7");
        println!("query right after cancel: {:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_secs(1));
        let _ = slow.join();

        // Transactions roll back cleanly and leave the session usable.
        one(&client, "CREATE OR REPLACE TABLE side.main.acct AS SELECT 1 AS id, 10 AS bal", None);
        assert!(client
            .execute_transaction(&[
                "UPDATE side.main.acct SET bal = 0".into(),
                "SELECT error('boom')".into(),
            ])
            .is_err());
        assert_eq!(client.meta_rows("SELECT bal FROM side.main.acct").unwrap()[0][0].as_deref(), Some("10"));
        client.execute_transaction(&["UPDATE side.main.acct SET bal = 5".into()]).unwrap();
        assert_eq!(client.meta_rows("SELECT bal FROM side.main.acct").unwrap()[0][0].as_deref(), Some("5"));

        // Timing: repeated small queries on the warm session.
        let t = Instant::now();
        for _ in 0..10 {
            one(&client, "SELECT 1", None);
        }
        println!("10 small queries: {:?}", t.elapsed());
    }

    /// Exports through the server session, from loaded rows and re-runs.
    #[test]
    #[ignore]
    fn quack_export() {
        use super::{ExportFormat, ExportRows};
        let client = client();
        one(&client, "CREATE OR REPLACE TABLE exp AS SELECT i, 'row ' || i AS label, DATE '2024-01-01' + i::INT AS d FROM range(50) t(i)", None);
        let dir = std::env::temp_dir().join(format!("duckplus-qexport-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let csv = dir.join("exp.csv");
        let rows = ExportRows::Query { sql: "FROM exp ORDER BY i", database: None };
        assert_eq!(client.export(rows, &ExportFormat::Csv, &csv).unwrap(), 50);
        assert_eq!(std::fs::read_to_string(&csv).unwrap().lines().count(), 51);
        let loaded = client.run("FROM exp ORDER BY i", 10, None).unwrap();
        let sql = dir.join("exp.sql");
        let fmt = ExportFormat::Sql { table: "exp_copy".into() };
        assert_eq!(client.export(ExportRows::Loaded(&loaded), &fmt, &sql).unwrap(), 10);
        let script = std::fs::read_to_string(&sql).unwrap();
        assert!(script.contains("\"d\" DATE"), "{script}");
        one(&client, &format!("{script}\nSELECT 1"), None);
        assert_eq!(one(&client, "SELECT count(*) FROM exp_copy", None), "10");

        // Whole tables: DDL from the server's catalog, rows streamed.
        let rel = client.catalog().unwrap().relations.into_iter().find(|r| r.name == "exp").unwrap();
        let t = super::TableExport { rel, structure: true, drop: true, data: true };
        let done = std::sync::atomic::AtomicU64::new(0);
        let out = dir.join("tables.sql");
        let n = client.export_tables(&[t], &super::TablesFormat::Sql { gzip: false }, &out, &done).unwrap();
        assert_eq!(n, 50);
        let script = std::fs::read_to_string(&out).unwrap();
        assert!(script.contains("CREATE TABLE exp("), "{script}");
        one(&client, "DROP TABLE exp; SELECT 1", None);
        one(&client, &format!("{script}\nSELECT 1"), None);
        assert_eq!(one(&client, "SELECT count(*) FROM exp", None), "50");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Quack cannot talk across the 1.x/2.x line, so connect() must fall back
    /// to the duckplus-quack1 helper for a 1.x server, transparently, and the
    /// whole client API must work through it. Needs the helper built
    /// (cargo build --manifest-path crates/quack1/Cargo.toml) and a 1.x
    /// server, e.g. in a DuckDB 1.5.x CLI kept open:
    ///   LOAD quack; SELECT * FROM quack_serve('quack:localhost:19591', token := 'sekret');
    /// DUCKPLUS_QUACK_OLD=quack:localhost:19591 DUCKPLUS_TOKEN=sekret cargo test quack_v1 -- --ignored --nocapture
    #[test]
    #[ignore]
    fn quack_v1_roundtrip() {
        let endpoint = std::env::var("DUCKPLUS_QUACK_OLD").unwrap();
        let token = std::env::var("DUCKPLUS_TOKEN").unwrap();
        let (client, info) = QuackClient::connect(&endpoint, &token, TlsMode::Auto).unwrap();
        assert!(info.version.starts_with("v1."), "{}", info.version);
        assert!(!client.is_local());

        // Query with rows crossing as Arrow IPC, truncation included.
        let r = client
            .run("SELECT range AS i, 'it''s' AS s FROM range(5000)", 1200, None)
            .unwrap();
        assert_eq!(r.rows, 1200);
        assert!(r.truncated);
        assert_eq!(r.cell(1100, 0).as_deref(), Some("1100"));
        assert_eq!(r.cell(0, 1).as_deref(), Some("it's"));
        assert_eq!(r.columns[0].type_name, "BIGINT");
        let ts = client
            .run("SELECT TIMESTAMPTZ '2024-01-01 10:00:00+00' AS t", 1, None)
            .unwrap();
        assert_eq!(ts.cell(0, 0).as_deref(), Some("2024-01-01 10:00:00+00:00"));

        // Metadata, catalog and editing go through the helper too.
        let cat = client.catalog().unwrap();
        assert!(!cat.databases.is_empty());
        assert!(cat.functions.iter().any(|(f, _)| f == "count"));
        client
            .run(
                "CREATE OR REPLACE TABLE v1_edit(id INT PRIMARY KEY, name TEXT); \
                 INSERT INTO v1_edit VALUES (1, 'a'), (2, 'b'); SELECT 1",
                10,
                None,
            )
            .unwrap();
        let rel = client
            .catalog()
            .unwrap()
            .relations
            .into_iter()
            .find(|r| r.name == "v1_edit")
            .unwrap();
        assert_eq!(
            client.declared_key(&rel).unwrap(),
            Some((KeyKind::Primary, vec!["id".to_string()]))
        );
        let bad = client.execute_transaction(&[
            format!("UPDATE {} SET name = 'A' WHERE id = 1", rel.qualified()),
            "SELECT error('boom')".into(),
        ]);
        assert!(bad.is_err());
        let r = client
            .run("SELECT name FROM v1_edit WHERE id = 1", 10, None)
            .unwrap();
        assert_eq!(r.cell(0, 0).as_deref(), Some("a"), "rolled back");
        client
            .execute_transaction(&[format!(
                "UPDATE {} SET name = 'A' WHERE id = 1",
                rel.qualified()
            )])
            .unwrap();

        // A fork shares the helper process but runs independently.
        let fork = client.fork().unwrap();
        assert_eq!(
            fork.run("SELECT count(*) FROM v1_edit", 10, None)
                .unwrap()
                .cell(0, 0)
                .as_deref(),
            Some("2")
        );

        // Cancel doesn't block the next query.
        let c2 = client.clone();
        let slow = std::thread::spawn(move || {
            c2.run(
                "SELECT sum(a.range * b.range) FROM range(40000) a, range(40000) b",
                10,
                None,
            )
        });
        std::thread::sleep(Duration::from_millis(200));
        client.cancel();
        let started = Instant::now();
        assert_eq!(
            client.run("SELECT 42", 10, None).unwrap().cell(0, 0).as_deref(),
            Some("42")
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        let _ = slow.join();

        // CSV import and both export shapes.
        let dir = std::env::temp_dir().join(format!("duckplus-v1-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let csv = dir.join("in.csv");
        std::fs::write(&csv, "id,name\n1,ada\n2,grace\n").unwrap();
        let target = ImportTarget {
            database: None,
            schema: "main".into(),
            table: format!("v1_import_{}", uuid::Uuid::new_v4().simple()),
        };
        let progress = ImportProgress::default();
        assert_eq!(client.import_csv(&csv, &target, &progress).unwrap(), 2);
        let out = dir.join("out.csv");
        let n = client
            .export(
                ExportRows::Query {
                    sql: &format!("SELECT * FROM {} ORDER BY id", quote_ident(&target.table)),
                    database: None,
                },
                &ExportFormat::Csv,
                &out,
            )
            .unwrap();
        assert_eq!(n, 2);
        assert!(std::fs::read_to_string(&out).unwrap().contains("grace"));
        let rel = client
            .catalog()
            .unwrap()
            .relations
            .into_iter()
            .find(|r| r.name == target.table)
            .unwrap();
        let sql_out = dir.join("out.sql");
        let done = AtomicU64::new(0);
        let n = client
            .export_tables(
                &[TableExport { rel, structure: true, drop: false, data: true }],
                &TablesFormat::Sql { gzip: false },
                &sql_out,
                &done,
            )
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(done.load(Relaxed), 1);
        assert!(std::fs::read_to_string(&sql_out).unwrap().contains("ada"));

        // Errors come back readable and without the token.
        let err = client.run("SELEC 1", 10, None).err().unwrap().to_string();
        assert!(!err.contains(&token), "{err}");
        client
            .run(&format!("DROP TABLE {}; DROP TABLE v1_edit; SELECT 1", quote_ident(&target.table)), 1, None)
            .unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Run a query, pause while the server is restarted, run another.
    #[test]
    #[ignore]
    fn quack_session_lost() {
        let client = client();
        assert_eq!(one(&client, "SELECT 1", None), "1");
        println!("restart the server now");
        std::thread::sleep(Duration::from_secs(8));
        assert_eq!(one(&client, "SELECT 2", None), "2");
        assert_eq!(client.meta_rows("SELECT 3").unwrap()[0][0].as_deref(), Some("3"));
    }
}

#[cfg(test)]
mod export_tests {
    use super::{ExportFormat, ExportRows, QuackClient, is_read_only_query};

    const TRICKY: &str = "SELECT * FROM (VALUES
        (1, 'plain', DATE '2024-01-02', TIMESTAMP '2024-01-02 03:04:05.678', 12.50::DECIMAL(9,2),
         'inf'::DOUBLE, [1, 2, 3], {'a': 1, 'b': 'x'}, '\\x00\\xFF'::BLOB, true),
        (2, 'it''s \"quoted\", with a comma
and a newline', NULL, NULL, -0.01::DECIMAL(9,2), 1.5, [], NULL, NULL, false),
        (3, NULL, DATE '1999-12-31', TIMESTAMP '1999-12-31 23:59:59', NULL, NULL, NULL,
         {'a': NULL, 'b': 'y'}, ''::BLOB, NULL)
    ) t(id, txt, d, ts, dec, dbl, lst, st, bl, flag)";

    #[test]
    fn exports_round_trip() {
        let dir = std::env::temp_dir().join(format!("duckplus-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("x.duckdb");
        duckdb::Connection::open(&db).unwrap();
        let (client, _) = QuackClient::connect_local(&db, false).unwrap();
        client.run(&format!("CREATE TABLE src AS {TRICKY}"), 1, None).unwrap();

        // From the loaded rows and from a re-run, to both formats.
        let loaded = client.run("FROM src ORDER BY id", 1000, None).unwrap();
        let sources = [
            ("loaded", ExportRows::Loaded(&loaded)),
            ("rerun", ExportRows::Query { sql: "FROM src ORDER BY id;", database: None }),
        ];
        for (name, rows) in sources {
            let sql_path = dir.join(format!("{name}.sql"));
            let fmt = ExportFormat::Sql { table: format!("copy_{name}") };
            assert_eq!(client.export(rows, &fmt, &sql_path).unwrap(), 3);
            // Loading the file recreates identical rows.
            let script = std::fs::read_to_string(&sql_path).unwrap();
            client.run(&script, 1, None).unwrap();
            let diff = client
                .meta_rows(&format!(
                    "SELECT count(*) FROM ((FROM src EXCEPT ALL FROM copy_{name}) \
                     UNION ALL (FROM copy_{name} EXCEPT ALL FROM src))"
                ))
                .unwrap();
            assert_eq!(diff[0][0].as_deref(), Some("0"), "{name}.sql:\n{script}");
        }

        let csv_path = dir.join("out.csv");
        let rows = ExportRows::Query { sql: "FROM src ORDER BY id", database: None };
        assert_eq!(client.export(rows, &ExportFormat::Csv, &csv_path).unwrap(), 3);
        let csv = std::fs::read_to_string(&csv_path).unwrap();
        assert!(csv.starts_with("id,txt,d,ts,dec,dbl,lst,st,bl,flag\n"), "{csv}");
        let back = client
            .meta_rows(&format!(
                "SELECT count(*), any_value(txt) FILTER (WHERE id = 2) FROM read_csv({}, header = true)",
                super::sql_literal(&csv_path.to_string_lossy())
            ))
            .unwrap();
        assert_eq!(back[0][0].as_deref(), Some("3"));
        assert!(back[0][1].as_deref().unwrap().contains("comma\nand a newline"));

        // No temp tables left behind.
        let left = client
            .meta_rows("SELECT count(*) FROM duckdb_tables() WHERE table_name LIKE '__duckplus_export_%'")
            .unwrap();
        assert_eq!(left[0][0].as_deref(), Some("0"));
        drop(client);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn read_only_queries() {
        for sql in [
            "SELECT 1",
            "  -- hi\n from t limit 5;",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "(SELECT 1) UNION (SELECT 2)",
            "describe t",
        ] {
            assert!(is_read_only_query(sql), "{sql}");
        }
        for sql in [
            "INSERT INTO t VALUES (1)",
            "DELETE FROM t",
            "SELECT 1; SELECT 2",
            "CREATE TABLE t AS SELECT 1",
            "UPDATE t SET a = 1",
            "",
        ] {
            assert!(!is_read_only_query(sql), "{sql}");
        }
    }
}

#[cfg(test)]
mod table_export_tests {
    use super::{QuackClient, TableExport, TablesFormat};
    use std::io::Read as _;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    fn setup() -> (std::path::PathBuf, QuackClient) {
        let dir = std::env::temp_dir().join(format!("duckplus-texport-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("src.duckdb");
        duckdb::Connection::open(&db).unwrap();
        let (client, _) = QuackClient::connect_local(&db, false).unwrap();
        client
            .run(
                "CREATE SCHEMA stripe;
                 CREATE TABLE stripe.refunds (id INTEGER PRIMARY KEY, amount DECIMAL(10,2) NOT NULL DEFAULT 0,
                   note VARCHAR, created TIMESTAMP, tags VARCHAR[], UNIQUE(note));
                 INSERT INTO stripe.refunds VALUES (1, 9.99, 'it''s', TIMESTAMP '2024-01-01 10:00', ['a','b']),
                   (2, 0, NULL, NULL, []);
                 CREATE TABLE \"Odd Name\" (x INTEGER CHECK (x > 0), y VARCHAR);
                 INSERT INTO \"Odd Name\" VALUES (1, 'a,b'), (2, NULL);
                 SELECT 1",
                1,
                None,
            )
            .unwrap();
        (dir, client)
    }

    fn tables(client: &QuackClient, structure: bool, drop: bool, data: bool) -> Vec<TableExport> {
        let catalog = client.catalog().unwrap();
        catalog
            .relations
            .iter()
            .filter(|r| !r.is_view)
            .map(|r| TableExport { rel: r.clone(), structure, drop, data })
            .collect()
    }

    fn load(script: &str) -> QuackClient {
        let path = std::env::temp_dir().join(format!("duckplus-load-{}.duckdb", uuid::Uuid::new_v4()));
        duckdb::Connection::open(&path).unwrap();
        let (fresh, _) = QuackClient::connect_local(&path, false).unwrap();
        fresh.run(&format!("{script}\nSELECT 1"), 1, None).unwrap();
        fresh
    }

    fn rows(c: &QuackClient, sql: &str) -> Vec<Vec<Option<String>>> {
        c.meta_rows(sql).unwrap()
    }

    #[test]
    fn sql_script_recreates_tables() {
        let (dir, client) = setup();
        let out = dir.join("all.sql");
        let done = AtomicU64::new(0);
        let n = client
            .export_tables(&tables(&client, true, true, true), &TablesFormat::Sql { gzip: false }, &out, &done)
            .unwrap();
        assert_eq!((n, done.load(Relaxed)), (4, 2));
        let script = std::fs::read_to_string(&out).unwrap();
        assert!(script.contains("CREATE SCHEMA IF NOT EXISTS \"stripe\";"), "{script}");
        assert!(script.contains("DROP TABLE IF EXISTS \"stripe\".\"refunds\";"), "{script}");
        assert!(!script.contains("src."), "no database names: {script}");

        let fresh = load(&script);
        let q = "SELECT count(*), sum(amount)::VARCHAR, max(note), max(len(tags)) FROM stripe.refunds";
        assert_eq!(rows(&fresh, q), rows(&client, q));
        let q = "SELECT count(*), string_agg(y, '|') FROM \"Odd Name\"";
        assert_eq!(rows(&fresh, q), rows(&client, q));
        // Keys, defaults and checks came along.
        let ddl = |c: &QuackClient| rows(c, "SELECT sql FROM duckdb_tables() ORDER BY table_name");
        assert_eq!(ddl(&fresh), ddl(&client));
        // DROP makes the script re-runnable.
        fresh.run(&format!("{script}\nSELECT 1"), 1, None).unwrap();
        assert_eq!(rows(&fresh, "SELECT count(*) FROM stripe.refunds")[0][0].as_deref(), Some("2"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn data_only_structure_only_and_gzip() {
        let (dir, client) = setup();
        let done = AtomicU64::new(0);
        let data = dir.join("data.sql");
        client.export_tables(&tables(&client, false, false, true), &TablesFormat::Sql { gzip: false }, &data, &done).unwrap();
        let script = std::fs::read_to_string(&data).unwrap();
        assert!(!script.contains("CREATE") && script.contains("INSERT INTO"), "{script}");

        let ddl = dir.join("ddl.sql.gz");
        client.export_tables(&tables(&client, true, false, false), &TablesFormat::Sql { gzip: true }, &ddl, &done).unwrap();
        let mut script = String::new();
        flate2::read::GzDecoder::new(std::fs::File::open(&ddl).unwrap()).read_to_string(&mut script).unwrap();
        assert!(script.contains("CREATE TABLE stripe.refunds") && !script.contains("INSERT"), "{script}");
        let fresh = load(&script);
        assert_eq!(rows(&fresh, "SELECT count(*) FROM stripe.refunds")[0][0].as_deref(), Some("0"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn csv_files_per_table() {
        let (dir, client) = setup();
        let folder = dir.join("csv");
        std::fs::create_dir_all(&folder).unwrap();
        let done = AtomicU64::new(0);
        let format = TablesFormat::Csv { header: true, delimiter: ';', null_as_empty: false, gzip: false };
        let n = client.export_tables(&tables(&client, false, false, true), &format, &folder, &done).unwrap();
        assert_eq!(n, 4);
        let odd = std::fs::read_to_string(folder.join("main.Odd Name.csv")).unwrap();
        assert_eq!(odd, "x;y\n1;a,b\n2;NULL\n");
        assert!(folder.join("stripe.refunds.csv").exists());

        // One table to one file, no header, NULL as empty, gzipped.
        let one = dir.join("odd.csv.gz");
        let odd_only: Vec<TableExport> =
            tables(&client, false, false, true).into_iter().filter(|t| t.rel.name == "Odd Name").collect();
        let format = TablesFormat::Csv { header: false, delimiter: ',', null_as_empty: true, gzip: true };
        client.export_tables(&odd_only, &format, &one, &done).unwrap();
        let mut csv = String::new();
        flate2::read::GzDecoder::new(std::fs::File::open(&one).unwrap()).read_to_string(&mut csv).unwrap();
        assert_eq!(csv, "1,\"a,b\"\n2,\n");
        std::fs::remove_dir_all(dir).ok();
    }
}
