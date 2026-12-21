use crate::core::{
    audit::CallDetails, config::ActivityConfig, error::Result, util::constant_time_eq,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::{rngs::OsRng, RngCore};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub key: String,
    pub job_owner_key: String,
    pub grouping: String,
    pub transport: String,
    pub session_id: Option<String>,
    pub client_name: Option<String>,
    pub client_version: Option<String>,
    pub oauth_client_id: Option<String>,
    pub oauth_client_name: Option<String>,
    pub user_agent: Option<String>,
}

impl Caller {
    pub fn scoped_session_key(job_owner_key: &str, session_id: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(job_owner_key.as_bytes());
        hash.update(b"\0");
        hash.update(session_id.as_bytes());
        format!("session:{:x}", hash.finalize())
    }

    pub fn from_scoped_session(session_id: &str, job_owner_key: &str) -> Self {
        Self {
            key: Self::scoped_session_key(job_owner_key, session_id),
            job_owner_key: job_owner_key.to_string(),
            grouping: "mcp_session".to_string(),
            transport: "http".to_string(),
            session_id: Some(session_id.to_string()),
            ..Default::default()
        }
    }

    pub fn group_by_thread(&mut self, thread_id: &str) {
        if thread_id.is_empty()
            || thread_id.len() > 128
            || !thread_id.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return;
        }
        let mut hash = Sha256::new();
        hash.update(self.job_owner_key.as_bytes());
        hash.update(b"\0");
        hash.update(thread_id.as_bytes());
        self.key = format!("conversation:{:x}", hash.finalize());
        self.grouping = "conversation".into();
        self.session_id = Some(thread_id.into());
    }

    pub fn from_key(key: &str, process_id: &str) -> Self {
        let (grouping, transport, session_id, stable_key) =
            if let Some(id) = key.strip_prefix("session:") {
                ("mcp_session", "http", Some(id.to_string()), key.to_string())
            } else if key.starts_with("bearer:")
                || key.starts_with("static-bearer:")
                || key.starts_with("oauth-grant:")
            {
                ("credential_group", "http", None, key.to_string())
            } else if key == "http:anonymous" {
                ("anonymous_group", "http", None, key.to_string())
            } else {
                (
                    "stdio_process",
                    "stdio",
                    None,
                    format!("stdio:{process_id}"),
                )
            };
        Self {
            job_owner_key: stable_key.clone(),
            key: stable_key,
            grouping: grouping.to_string(),
            transport: transport.to_string(),
            session_id,
            ..Default::default()
        }
    }
}

pub struct Event {
    pub caller: Caller,
    pub started_ms: i64,
    pub duration_ms: f64,
    pub kind: &'static str,
    pub name: String,
    pub status: &'static str,
    pub target: Option<String>,
    pub argument_keys: Vec<String>,
    pub rpc_error_code: Option<i64>,
    pub details: Option<CallDetails>,
}

#[derive(Debug, Deserialize, Default)]
pub struct Query {
    pub hours: Option<i64>,
    pub limit: Option<usize>,
    pub before: Option<i64>,
    pub session: Option<String>,
    pub client: Option<String>,
    pub target: Option<String>,
    pub tool: Option<String>,
    pub status: Option<String>,
    pub search: Option<String>,
}

pub struct ActivityStore {
    conn: Mutex<Connection>,
    read_conn: Mutex<Connection>,
    config: ActivityConfig,
    writes: AtomicUsize,
}

impl ActivityStore {
    pub fn open(path: &Path, config: &ActivityConfig) -> Result<Self> {
        let dir = path.parent().ok_or_else(|| {
            crate::core::error::Error::Config("activity database_path has no parent".into())
        })?;
        #[cfg(unix)]
        let new_dir = !dir.exists();
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Never chmod an existing arbitrary parent (e.g. /tmp).
            if new_dir {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
            if fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
                return Err(crate::core::error::Error::Config(format!(
                    "activity database directory {} must be private (mode 0700)",
                    dir.display()
                )));
            }
        }
        let mut options = OpenOptions::new();
        options.write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(3))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS sessions (
                session_key TEXT PRIMARY KEY,
                grouping TEXT NOT NULL,
                transport TEXT NOT NULL,
                session_id TEXT,
                client_name TEXT,
                client_version TEXT,
                oauth_client_id TEXT,
                oauth_client_name TEXT,
                user_agent TEXT,
                first_seen_ms INTEGER NOT NULL,
                last_seen_ms INTEGER NOT NULL,
                ended_ms INTEGER,
                total_calls INTEGER NOT NULL DEFAULT 0,
                error_calls INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS calls (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL REFERENCES sessions(session_key),
                started_ms INTEGER NOT NULL,
                duration_ms REAL NOT NULL,
                kind TEXT NOT NULL,
                name TEXT NOT NULL,
                status TEXT NOT NULL,
                target TEXT,
                argument_keys TEXT NOT NULL,
                rpc_error_code INTEGER
             );
             CREATE INDEX IF NOT EXISTS idx_calls_time ON calls(started_ms DESC);
             CREATE INDEX IF NOT EXISTS idx_calls_session ON calls(session_key, started_ms DESC);
             CREATE INDEX IF NOT EXISTS idx_calls_name_time ON calls(name, started_ms DESC);
             CREATE INDEX IF NOT EXISTS idx_calls_status_time ON calls(status, started_ms DESC);
             CREATE INDEX IF NOT EXISTS idx_calls_target_time ON calls(target, started_ms DESC);
             CREATE TABLE IF NOT EXISTS call_details (
               call_id INTEGER PRIMARY KEY REFERENCES calls(id) ON DELETE CASCADE,
               command_text TEXT,
               cwd TEXT,
               request_json TEXT NOT NULL,
               response_json TEXT NOT NULL,
               request_truncated INTEGER NOT NULL DEFAULT 0,
               response_truncated INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_sessions_last_seen ON sessions(last_seen_ms DESC);
             CREATE TABLE IF NOT EXISTS dashboard_sessions (
               token_hash TEXT PRIMARY KEY,
               auth_binding TEXT NOT NULL,
               created_ms INTEGER NOT NULL,
               expires_ms INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_dashboard_expires ON dashboard_sessions(expires_ms);",
        )?;
        let read_conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        read_conn.busy_timeout(Duration::from_secs(3))?;
        read_conn.execute_batch("PRAGMA temp_store=MEMORY;")?;
        let store = Self {
            conn: Mutex::new(conn),
            read_conn: Mutex::new(read_conn),
            config: config.clone(),
            writes: AtomicUsize::new(0),
        };
        store.cleanup()?;
        Ok(store)
    }

    /// Browser-only session. Store hashes rather than bearer cookie values.
    pub fn issue_dashboard_session(&self, password: &str) -> Result<String> {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let token = URL_SAFE_NO_PAD.encode(bytes);
        let now = now_ms();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM dashboard_sessions WHERE expires_ms <= ?1",
            params![now],
        )?;
        tx.execute(
            "INSERT INTO dashboard_sessions(token_hash,auth_binding,created_ms,expires_ms)
             VALUES (?1,?2,?3,?4)",
            params![
                session_hash(&token),
                session_auth_binding(&token, password),
                now,
                now + 12 * 3_600_000
            ],
        )?;
        tx.execute(
            "DELETE FROM dashboard_sessions WHERE token_hash NOT IN
                (SELECT token_hash FROM dashboard_sessions ORDER BY created_ms DESC LIMIT 128)",
            [],
        )?;
        tx.commit()?;
        Ok(token)
    }

    pub fn dashboard_session_valid(&self, token: &str, password: &str) -> Result<bool> {
        if token.len() != 43
            || !token
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-' || ch == b'_')
        {
            return Ok(false);
        }
        let conn = self.conn.lock().unwrap();
        let saved = conn.query_row(
            "SELECT auth_binding FROM dashboard_sessions
             WHERE token_hash=?1 AND expires_ms > ?2",
            params![session_hash(token), now_ms()],
            |row| row.get::<_, String>(0),
        );
        match saved {
            Ok(saved) => Ok(constant_time_eq(
                saved.as_bytes(),
                session_auth_binding(token, password).as_bytes(),
            )),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    pub fn revoke_dashboard_session(&self, token: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "DELETE FROM dashboard_sessions WHERE token_hash=?1",
            params![session_hash(token)],
        )?;
        Ok(())
    }

    pub fn record(&self, event: Event) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let caller = event.caller;
        let truncate =
            |value: Option<String>, n| value.map(|v| v.chars().take(n).collect::<String>());
        let name = truncate(caller.client_name, 128);
        let version = truncate(caller.client_version, 64);
        let user_agent = truncate(caller.user_agent, 256);
        let oauth_name = truncate(caller.oauth_client_name, 128);
        let oauth_id = truncate(caller.oauth_client_id, 256);
        tx.execute(
            "INSERT INTO sessions
              (session_key, grouping, transport, session_id, client_name, client_version,
               oauth_client_id, oauth_client_name, user_agent, first_seen_ms, last_seen_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)
             ON CONFLICT(session_key) DO UPDATE SET
               last_seen_ms=MAX(sessions.last_seen_ms,excluded.last_seen_ms),
               first_seen_ms=MIN(sessions.first_seen_ms,excluded.first_seen_ms),
               client_name=COALESCE(excluded.client_name, sessions.client_name),
               client_version=COALESCE(excluded.client_version, sessions.client_version),
               oauth_client_id=COALESCE(excluded.oauth_client_id, sessions.oauth_client_id),
               oauth_client_name=COALESCE(excluded.oauth_client_name, sessions.oauth_client_name),
               user_agent=COALESCE(sessions.user_agent, excluded.user_agent)",
            params![
                caller.key,
                caller.grouping,
                caller.transport,
                caller.session_id,
                name,
                version,
                oauth_id,
                oauth_name,
                user_agent,
                event.started_ms
            ],
        )?;
        tx.execute(
            "INSERT INTO calls (session_key, started_ms, duration_ms, kind, name, status,
                target, argument_keys, rpc_error_code)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                caller.key,
                event.started_ms,
                event.duration_ms.max(0.0),
                event.kind,
                event.name.chars().take(128).collect::<String>(),
                event.status,
                event
                    .target
                    .map(|t| t.chars().take(128).collect::<String>()),
                serde_json::to_string(&event.argument_keys)?,
                event.rpc_error_code
            ],
        )?;
        if let Some(details) = event.details {
            tx.execute(
                "INSERT INTO call_details
                    (call_id,command_text,cwd,request_json,response_json,
                     request_truncated,response_truncated)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    tx.last_insert_rowid(),
                    details.command,
                    details.cwd,
                    details.request_json,
                    details.response_json,
                    details.request_truncated,
                    details.response_truncated
                ],
            )?;
        }
        tx.execute(
            "UPDATE sessions SET total_calls=total_calls+1,
                error_calls=error_calls+?2 WHERE session_key=?1",
            params![caller.key, i64::from(event.status == "error")],
        )?;
        tx.commit()?;
        drop(conn);
        if self.writes.fetch_add(1, Ordering::Relaxed) % 512 == 511 {
            self.cleanup()?;
        }
        Ok(())
    }

    pub fn end_session(&self, key: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE sessions SET ended_ms=?2 WHERE session_key=?1",
            params![key, now_ms()],
        )?;
        Ok(())
    }

    fn cleanup(&self) -> Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        let cutoff = now_ms() - (self.config.retention_days as i64) * 86_400_000;
        tx.execute("DELETE FROM calls WHERE started_ms < ?1", params![cutoff])?;
        tx.execute(
            "DELETE FROM dashboard_sessions WHERE expires_ms <= ?1",
            params![now_ms()],
        )?;
        tx.execute(
            "DELETE FROM calls WHERE id <= COALESCE(
                (SELECT id FROM calls ORDER BY id DESC LIMIT 1 OFFSET ?1), -1)",
            params![self.config.max_calls as i64],
        )?;
        tx.execute(
            "DELETE FROM sessions
             WHERE NOT EXISTS (SELECT 1 FROM calls WHERE calls.session_key=sessions.session_key)",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn call_details(&self, call_id: i64) -> Result<Option<Value>> {
        if call_id <= 0 {
            return Ok(None);
        }
        let conn = self.read_conn.lock().unwrap_or_else(|e| e.into_inner());
        let sql = format!(
            "SELECT c.id, c.started_ms, c.duration_ms, c.kind, c.name, c.status,
                    c.target, c.rpc_error_code, s.session_key, s.grouping, s.session_id,
                    {CLIENT_SQL} AS client,
                    d.command_text, d.cwd, d.request_json, d.response_json,
                    d.request_truncated, d.response_truncated
             FROM calls c
             JOIN sessions s ON c.session_key = s.session_key
             LEFT JOIN call_details d ON d.call_id = c.id
             WHERE c.id=?1"
        );
        match conn.query_row(&sql, params![call_id], |row| {
            let arguments: Option<String> = row.get(14)?;
            let result: Option<String> = row.get(15)?;
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "started_ms": row.get::<_, i64>(1)?,
                "duration_ms": row.get::<_, f64>(2)?,
                "kind": row.get::<_, String>(3)?,
                "name": row.get::<_, String>(4)?,
                "status": row.get::<_, String>(5)?,
                "target": row.get::<_, Option<String>>(6)?,
                "rpc_error_code": row.get::<_, Option<i64>>(7)?,
                "session_key": row.get::<_, String>(8)?,
                "grouping": row.get::<_, String>(9)?,
                "session_id": row.get::<_, Option<String>>(10)?,
                "client": row.get::<_, String>(11)?,
                "available": arguments.is_some(),
                "command": row.get::<_, Option<String>>(12)?,
                "cwd": row.get::<_, Option<String>>(13)?,
                "arguments": arguments.and_then(|value| serde_json::from_str::<Value>(&value).ok()),
                "result": result.and_then(|value| serde_json::from_str::<Value>(&value).ok()),
                "request_truncated": row.get::<_, Option<bool>>(16)?.unwrap_or(false),
                "response_truncated": row.get::<_, Option<bool>>(17)?.unwrap_or(false)
            }))
        }) {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn query(&self, query: Query) -> Result<Value> {
        let hours = query.hours.unwrap_or(24).clamp(1, 24 * 30);
        let limit = query.limit.unwrap_or(60).clamp(1, 200);
        let since = now_ms() - hours * 3_600_000;
        let mut where_parts = vec!["c.started_ms >= ?".to_string()];
        let mut base_args = vec![SqlValue::Integer(since)];
        let clean = |v: Option<String>| {
            v.map(|s| s.chars().take(128).collect::<String>())
                .filter(|s| !s.is_empty())
        };
        if let Some(client) = clean(query.client) {
            where_parts.push(format!("{CLIENT_SQL} = ?"));
            base_args.push(SqlValue::Text(client));
        }
        if let Some(target) = clean(query.target) {
            where_parts.push("c.target = ?".into());
            base_args.push(SqlValue::Text(target));
        }
        if let Some(tool) = clean(query.tool) {
            where_parts.push("c.name = ?".into());
            base_args.push(SqlValue::Text(tool));
        }
        if let Some(status) = clean(query.status) {
            if status == "ok" || status == "error" {
                where_parts.push("c.status = ?".into());
                base_args.push(SqlValue::Text(status));
            }
        }
        if let Some(search) = clean(query.search) {
            let value = format!(
                "%{}%",
                search
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            where_parts.push(format!("(c.name LIKE ? ESCAPE '\\' OR c.target LIKE ? ESCAPE '\\' OR {CLIENT_SQL} LIKE ? ESCAPE '\\' OR EXISTS (SELECT 1 FROM call_details d WHERE d.call_id = c.id AND (d.command_text LIKE ? ESCAPE '\\' OR d.request_json LIKE ? ESCAPE '\\')))"));
            for _ in 0..5 {
                base_args.push(SqlValue::Text(value.clone()));
            }
        }
        let sessions_where = where_parts.join(" AND ");
        let mut filtered_args = Vec::new();
        let filtered_where = if let Some(session) = query.session.filter(|s| !s.is_empty()) {
            filtered_args.push(SqlValue::Text(session));
            "session_key = ?"
        } else {
            "1 = 1"
        };

        let mut conn = self.read_conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        tx.execute("DROP TABLE IF EXISTS temp._activity_filtered", [])?;
        tx.execute(
            &format!(
                "CREATE TEMP TABLE _activity_filtered AS
                 SELECT c.id, c.session_key, c.started_ms, c.duration_ms, c.kind, c.name, c.status,
                        c.target, {CLIENT_SQL} AS client
                 FROM calls c JOIN sessions s ON c.session_key=s.session_key
                 WHERE {sessions_where}"
            ),
            params_from_iter(base_args.iter()),
        )?;

        let (count, errors, distinct_sessions, distinct_clients, avg_ms): (
            i64,
            i64,
            i64,
            i64,
            f64,
        ) = tx.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM(status='error'),0),
                    COUNT(DISTINCT session_key), COUNT(DISTINCT client),
                    COALESCE(AVG(duration_ms),0)
                 FROM temp._activity_filtered
                 WHERE {filtered_where}"
            ),
            params_from_iter(filtered_args.iter()),
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;

        let p95_ms: Option<f64> = if count > 0 {
            let mut percentile_args = filtered_args.clone();
            percentile_args.push(SqlValue::Integer(
                ((count as f64 * 0.95).ceil() as i64 - 1).max(0),
            ));
            tx.query_row(
                &format!(
                    "SELECT duration_ms FROM temp._activity_filtered
                     WHERE {filtered_where}
                     ORDER BY duration_ms ASC LIMIT 1 OFFSET ?"
                ),
                params_from_iter(percentile_args.iter()),
                |row| row.get(0),
            )
            .ok()
        } else {
            None
        };

        let mut top_tools = Vec::new();
        {
            let mut stmt = tx.prepare(&format!(
                "SELECT name, kind, COUNT(*), COALESCE(SUM(status='error'),0)
                 FROM temp._activity_filtered
                 WHERE {filtered_where} AND kind='tool'
                 GROUP BY name, kind ORDER BY COUNT(*) DESC LIMIT 10"
            ))?;
            let rows = stmt.query_map(params_from_iter(filtered_args.iter()), |row| {
                Ok(json!({
                    "name": row.get::<_,String>(0)?, "kind": row.get::<_,String>(1)?,
                    "count": row.get::<_,i64>(2)?, "errors": row.get::<_,i64>(3)?
                }))
            })?;
            for row in rows {
                top_tools.push(row?);
            }
        }

        let mut top_targets = Vec::new();
        {
            let mut stmt = tx.prepare(&format!(
                "SELECT target, COUNT(*), COALESCE(SUM(status='error'),0)
                 FROM temp._activity_filtered
                 WHERE {filtered_where} AND target IS NOT NULL AND TRIM(target) != ''
                 GROUP BY target ORDER BY COUNT(*) DESC, target ASC LIMIT 50"
            ))?;
            let rows = stmt.query_map(params_from_iter(filtered_args.iter()), |row| {
                Ok(json!({
                    "name": row.get::<_, String>(0)?,
                    "count": row.get::<_, i64>(1)?,
                    "errors": row.get::<_, i64>(2)?
                }))
            })?;
            for row in rows {
                top_targets.push(row?);
            }
        }

        let mut trend = Vec::new();
        {
            let mut stmt = tx.prepare(&format!(
                "SELECT CAST(started_ms / 3600000 AS INTEGER), COUNT(*),
                    COALESCE(SUM(status='error'),0)
                 FROM temp._activity_filtered
                 WHERE {filtered_where}
                 GROUP BY 1 ORDER BY 1"
            ))?;
            for row in stmt.query_map(params_from_iter(filtered_args.iter()), |row| {
                Ok(json!({
                    "hour": row.get::<_,i64>(0)?, "count": row.get::<_,i64>(1)?,
                    "errors": row.get::<_,i64>(2)?
                }))
            })? {
                trend.push(row?);
            }
        }

        let mut sessions = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT s.session_key,s.grouping,s.transport,s.session_id,
                    s.client_name,s.client_version,s.oauth_client_name,s.user_agent,
                    s.first_seen_ms,s.last_seen_ms,s.ended_ms,COUNT(*),
                    COALESCE(SUM(f.status='error'),0),MAX(f.started_ms),MIN(f.client)
                 FROM temp._activity_filtered f JOIN sessions s ON f.session_key=s.session_key
                 GROUP BY s.session_key ORDER BY MAX(f.started_ms) DESC LIMIT 100",
            )?;
            for row in stmt.query_map([], |r| {
                Ok(json!({
                    "key": r.get::<_,String>(0)?, "grouping": r.get::<_,String>(1)?,
                    "transport": r.get::<_,String>(2)?, "session_id": r.get::<_,Option<String>>(3)?,
                    "client_name": r.get::<_,Option<String>>(4)?,
                    "client_version": r.get::<_,Option<String>>(5)?,
                    "oauth_client_name": r.get::<_,Option<String>>(6)?,
                    "user_agent": r.get::<_,Option<String>>(7)?,
                    "first_seen_ms": r.get::<_,i64>(8)?,
                    "last_seen_ms": r.get::<_,i64>(9)?,
                    "ended_ms": r.get::<_,Option<i64>>(10)?,
                    "count": r.get::<_,i64>(11)?, "errors": r.get::<_,i64>(12)?,
                    "last_call_ms": r.get::<_,i64>(13)?, "client": r.get::<_,String>(14)?
                }))
            })? {
                sessions.push(row?);
            }
        }

        let mut call_args = filtered_args;
        let mut call_where = filtered_where.to_string();
        if let Some(before) = query.before.filter(|id| *id > 0) {
            call_where.push_str(" AND id < ?");
            call_args.push(SqlValue::Integer(before));
        }
        call_args.push(SqlValue::Integer(limit as i64 + 1));
        let mut calls = Vec::new();
        {
            let mut stmt = tx.prepare(&format!(
                "SELECT c.id,c.started_ms,c.duration_ms,c.kind,c.name,c.status,
                    c.target,c.argument_keys,c.rpc_error_code,s.session_key,s.grouping,
                    s.transport,page.client,s.client_version,
                    SUBSTR(d.command_text,1,240),d.cwd,(d.call_id IS NOT NULL),s.session_id
                 FROM (
                    SELECT id, client FROM temp._activity_filtered
                    WHERE {call_where}
                    ORDER BY id DESC LIMIT ?
                 ) page
                 JOIN calls c ON c.id=page.id
                 JOIN sessions s ON c.session_key=s.session_key
                 LEFT JOIN call_details d ON d.call_id=c.id
                 ORDER BY c.id DESC"
            ))?;
            for row in stmt.query_map(params_from_iter(call_args.iter()), |r| {
                let keys: String = r.get(7)?;
                Ok(json!({
                    "id": r.get::<_,i64>(0)?, "started_ms": r.get::<_,i64>(1)?,
                    "duration_ms": r.get::<_,f64>(2)?, "kind": r.get::<_,String>(3)?,
                    "name": r.get::<_,String>(4)?, "status": r.get::<_,String>(5)?,
                    "target": r.get::<_,Option<String>>(6)?,
                    "argument_keys": serde_json::from_str::<Value>(&keys).unwrap_or(json!([])),
                    "rpc_error_code": r.get::<_,Option<i64>>(8)?,
                    "session_key": r.get::<_,String>(9)?,
                    "grouping": r.get::<_,String>(10)?, "transport": r.get::<_,String>(11)?,
                    "client": r.get::<_,String>(12)?, "client_version": r.get::<_,Option<String>>(13)?,
                    "command_preview": r.get::<_,Option<String>>(14)?,
                    "cwd": r.get::<_,Option<String>>(15)?,
                    "has_details": r.get::<_,bool>(16)?,
                    "session_id": r.get::<_,Option<String>>(17)?
                }))
            })? {
                calls.push(row?);
            }
        }
        tx.execute("DROP TABLE IF EXISTS temp._activity_filtered", [])?;
        tx.commit()?;

        let has_more = calls.len() > limit;
        if has_more {
            calls.pop();
        }
        let next_before = if has_more {
            calls.last().and_then(|c| c["id"].as_i64())
        } else {
            None
        };
        Ok(json!({
            "window_hours": hours,
            "summary": {"count": count, "errors":errors, "sessions":distinct_sessions,
                "clients":distinct_clients, "avg_ms":avg_ms, "p95_ms":p95_ms},
            "top_tools":top_tools, "top_targets":top_targets, "trend":trend, "sessions":sessions, "calls":calls,
            "next_before":next_before
        }))
    }
}

const CLIENT_SQL: &str =
    "COALESCE(NULLIF(s.client_name,''),NULLIF(s.oauth_client_name,''),NULLIF(s.user_agent,''),'Unknown')";

fn session_hash(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

fn session_auth_binding(token: &str, password: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"target-ops/dashboard-session/v1");
    hasher.update(token.as_bytes());
    hasher.update(password.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn store() -> (tempfile::TempDir, ActivityStore) {
        let dir = tempdir().unwrap();
        let store = ActivityStore::open(
            &dir.path().join("activity/calls.sqlite3"),
            &ActivityConfig::default(),
        )
        .unwrap();
        (dir, store)
    }

    #[test]
    fn browser_session_survives_restart_and_rejects_password_change() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("private/activity.sqlite");
        let store = ActivityStore::open(&path, &ActivityConfig::default()).unwrap();
        let token = store
            .issue_dashboard_session("test-only-passphrase")
            .unwrap();
        assert!(store
            .dashboard_session_valid(&token, "test-only-passphrase")
            .unwrap());
        assert!(!store.dashboard_session_valid(&token, "invalid").unwrap());
        assert!(!store
            .dashboard_session_valid("not-a-token", "test-only-passphrase")
            .unwrap());
        drop(store);
        let reopened = ActivityStore::open(&path, &ActivityConfig::default()).unwrap();
        assert!(reopened
            .dashboard_session_valid(&token, "test-only-passphrase")
            .unwrap());
        assert!(!reopened
            .dashboard_session_valid(&token, "changed-password")
            .unwrap());
        let bytes = fs::read(&path).unwrap();
        assert!(!bytes
            .windows(token.len())
            .any(|slice| slice == token.as_bytes()));
        reopened.revoke_dashboard_session(&token).unwrap();
        assert!(!reopened
            .dashboard_session_valid(&token, "test-only-passphrase")
            .unwrap());
    }

    #[test]
    fn attribution_filtering_and_persistence() {
        let (dir, store) = store();
        let now = now_ms();
        let mut caller = Caller::from_key("session:abc", "test");
        caller.client_name = Some("Claude Desktop".into());
        caller.client_version = Some("1.2".into());
        store
            .record(Event {
                caller: caller.clone(),
                started_ms: now,
                duration_ms: 42.0,
                kind: "tool",
                name: "exec".into(),
                status: "ok",
                target: Some("ssh:mac".into()),
                argument_keys: vec!["command".into(), "target".into()],
                rpc_error_code: None,
                details: None,
            })
            .unwrap();
        store
            .record(Event {
                caller,
                started_ms: now,
                duration_ms: 25.0,
                kind: "tool",
                name: "file_read".into(),
                status: "error",
                target: None,
                argument_keys: vec!["path".into()],
                rpc_error_code: None,
                details: None,
            })
            .unwrap();
        let data = store
            .query(Query {
                client: Some("Claude Desktop".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(data["summary"]["count"], 2);
        assert_eq!(data["summary"]["errors"], 1);
        assert_eq!(data["summary"]["sessions"], 1);
        assert_eq!(data["calls"][0]["name"], "file_read");
        assert_eq!(data["sessions"][0]["client_version"], "1.2");
        assert_eq!(
            data["calls"][1]["argument_keys"],
            json!(["command", "target"])
        );
        assert_eq!(
            store
                .query(Query {
                    status: Some("error".into()),
                    ..Default::default()
                })
                .unwrap()["summary"]["count"],
            1
        );
        assert_eq!(data["summary"]["p95_ms"], json!(42.0));
        assert_eq!(
            store
                .query(Query {
                    search: Some("ssh:mac".into()),
                    ..Default::default()
                })
                .unwrap()["summary"]["count"],
            1
        );
        assert_eq!(
            store
                .query(Query {
                    search: Some("%".into()),
                    ..Default::default()
                })
                .unwrap()["summary"]["count"],
            0
        );
        let first = store
            .query(Query {
                limit: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(first["calls"].as_array().unwrap().len(), 1);
        let next = first["next_before"].as_i64().unwrap();
        assert_eq!(
            store
                .query(Query {
                    limit: Some(1),
                    before: Some(next),
                    ..Default::default()
                })
                .unwrap()["calls"][0]["name"],
            "exec"
        );
        drop(store);
        let reopened = ActivityStore::open(
            &dir.path().join("activity/calls.sqlite3"),
            &ActivityConfig::default(),
        )
        .unwrap();
        assert_eq!(
            reopened.query(Query::default()).unwrap()["summary"]["count"],
            2
        );
    }

    #[test]
    fn completion_order_cannot_regress_session_timestamps() {
        let (_dir, store) = store();
        let now = now_ms();
        for started in [now, now - 5_000] {
            store
                .record(Event {
                    caller: Caller::from_key("session:out-of-order", "test"),
                    started_ms: started,
                    duration_ms: 0.25,
                    kind: "tool",
                    name: "ping".into(),
                    status: "ok",
                    target: None,
                    argument_keys: vec![],
                    rpc_error_code: None,
                    details: None,
                })
                .unwrap();
        }
        let data = store.query(Query::default()).unwrap();
        assert_eq!(data["sessions"][0]["first_seen_ms"], now - 5_000);
        assert_eq!(data["sessions"][0]["last_seen_ms"], now);
    }

    #[cfg(unix)]
    #[test]
    fn existing_public_directory_is_not_chmodded() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let public_dir = tmp.path().join("existing");
        fs::create_dir_all(&public_dir).unwrap();
        fs::set_permissions(&public_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let result = ActivityStore::open(
            &public_dir.join("calls.sqlite3"),
            &ActivityConfig::default(),
        );
        assert!(result.is_err());
        assert_eq!(
            fs::metadata(&public_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn credential_group_survives_http_client_recreation() {
        for key in ["bearer:hash", "static-bearer:hash", "oauth-grant:principal"] {
            let caller = Caller::from_key(key, "http");
            assert_eq!(caller.key, key);
            assert_eq!(caller.job_owner_key, key);
            assert_eq!(caller.transport, "http");
            assert_eq!(caller.grouping, "credential_group");
            assert_eq!(caller.session_id, None);
        }
    }

    #[test]
    fn retention_count_and_grouping() {
        let (dir, _) = store();
        let cfg = ActivityConfig {
            max_calls: 2,
            ..ActivityConfig::default()
        };
        let store = ActivityStore::open(&dir.path().join("activity/calls.sqlite3"), &cfg).unwrap();
        for i in 0..3 {
            let caller = Caller::from_key(&format!("bearer:{i}"), "test");
            assert_eq!(caller.grouping, "credential_group");
            store
                .record(Event {
                    caller,
                    started_ms: now_ms(),
                    duration_ms: 0.0,
                    kind: "protocol",
                    name: "ping".into(),
                    status: "ok",
                    target: None,
                    argument_keys: vec![],
                    rpc_error_code: None,
                    details: None,
                })
                .unwrap();
        }
        store.cleanup().unwrap();
        assert_eq!(
            store.query(Query::default()).unwrap()["summary"]["count"],
            2
        );
        // Sessions whose calls were all pruned by max_calls must also be removed.
        let remaining_sessions: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining_sessions, 2);
    }

    #[test]
    fn materialized_read_only_query_supports_session_filter_and_concurrent_reads_while_writer_locked(
    ) {
        let (_dir, store) = store();
        let now = now_ms();
        let c1 = Caller::from_scoped_session("sess-1", "oauth-grant:g1");
        let c2 = Caller::from_scoped_session("sess-2", "oauth-grant:g2");
        assert_ne!(c1.key, c2.key);

        store
            .record(Event {
                caller: c1.clone(),
                started_ms: now - 1000,
                duration_ms: 15.0,
                kind: "tool",
                name: "exec".into(),
                status: "ok",
                target: Some("local".into()),
                argument_keys: vec!["command".into()],
                rpc_error_code: None,
                details: Some(CallDetails::from_arguments(
                    "exec",
                    Some(&json!({"command": "echo needle-alpha"})),
                )),
            })
            .unwrap();
        store
            .record(Event {
                caller: c2,
                started_ms: now,
                duration_ms: 80.0,
                kind: "tool",
                name: "exec".into(),
                status: "error",
                target: Some("local".into()),
                argument_keys: vec!["command".into()],
                rpc_error_code: Some(-32000),
                details: Some(CallDetails::from_arguments(
                    "exec",
                    Some(&json!({"command": "echo needle-beta"})),
                )),
            })
            .unwrap();

        // Hold the write connection mutex to prove query() and call_details() use the independent
        // read-only WAL connection and never deadlock/block on the writer lock.
        let _write_guard = store.conn.lock().unwrap();
        let filtered = store
            .query(Query {
                search: Some("needle".into()),
                session: Some(c1.key.clone()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(filtered["summary"]["count"], 1);
        assert_eq!(filtered["summary"]["errors"], 0);
        // Sidebar sessions list still reflects all sessions matching the search before session filter.
        assert_eq!(filtered["sessions"].as_array().unwrap().len(), 2);
        let call_id = filtered["calls"][0]["id"].as_i64().unwrap();
        let detail = store.call_details(call_id).unwrap().unwrap();
        assert_eq!(detail["command"], "echo needle-alpha");
    }

    #[test]
    fn target_filtering_top_targets_aggregation_and_call_details_metadata() {
        let (_dir, store) = store();
        let now = now_ms();

        // Confirm idx_calls_target_time index exists in schema.
        let index_exists: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_calls_target_time'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_exists, 1);

        let mut c1 = Caller::from_scoped_session("sess-a", "oauth-grant:g1");
        c1.client_name = Some("Claude Desktop".into());
        let mut c2 = Caller::from_scoped_session("sess-b", "oauth-grant:g2");
        c2.client_name = Some("Cursor".into());

        let samples = [
            (&c1, "exec", "ok", Some("ssh:prod-a"), Some("uptime")),
            (&c1, "file_read", "ok", Some("ssh:prod-a"), None),
            (
                &c1,
                "exec",
                "error",
                Some("ssh:prod-a"),
                Some("systemctl restart nginx"),
            ),
            (&c2, "exec", "ok", Some("ssh:prod-b"), Some("df -h")),
            (&c2, "file_write", "error", Some("ssh:prod-b"), None),
            (&c2, "exec", "ok", Some("local"), Some("uname -a")),
            (&c1, "server_info", "ok", None, None),
            (&c1, "ping", "error", Some(""), None),
            (&c2, "ping", "ok", Some("   "), None),
        ];

        for (i, (caller, name, status, target, cmd)) in samples.into_iter().enumerate() {
            store
                .record(Event {
                    caller: caller.clone(),
                    started_ms: now - (10_000 - i as i64 * 100),
                    duration_ms: 10.0 + i as f64,
                    kind: "tool",
                    name: name.into(),
                    status,
                    target: target.map(str::to_string),
                    argument_keys: vec![],
                    rpc_error_code: if status == "error" {
                        Some(-32000)
                    } else {
                        None
                    },
                    details: cmd
                        .map(|c| CallDetails::from_arguments(name, Some(&json!({"command": c})))),
                })
                .unwrap();
        }

        // Unfiltered query: top_targets ordered by count DESC and ignores None/empty/whitespace.
        let all = store.query(Query::default()).unwrap();
        assert_eq!(all["summary"]["count"], 9);
        assert_eq!(
            all["top_targets"],
            json!([
                {"name": "ssh:prod-a", "count": 3, "errors": 1},
                {"name": "ssh:prod-b", "count": 2, "errors": 1},
                {"name": "local", "count": 1, "errors": 0},
            ])
        );

        // Exact target filter.
        let prod_a = store
            .query(Query {
                target: Some("ssh:prod-a".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(prod_a["summary"]["count"], 3);
        assert_eq!(prod_a["summary"]["errors"], 1);
        assert_eq!(
            prod_a["top_targets"],
            json!([{"name": "ssh:prod-a", "count": 3, "errors": 1}])
        );
        assert!(prod_a["calls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|call| call["target"] == "ssh:prod-a"));

        // Multi-condition combination: target + status + tool + client + session.
        let combined = store
            .query(Query {
                target: Some("ssh:prod-a".into()),
                status: Some("error".into()),
                tool: Some("exec".into()),
                client: Some("Claude Desktop".into()),
                session: Some(c1.key.clone()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(combined["summary"]["count"], 1);
        assert_eq!(combined["summary"]["errors"], 1);
        assert_eq!(combined["calls"][0]["name"], "exec");
        assert_eq!(combined["calls"][0]["target"], "ssh:prod-a");

        // Nonexistent target yields empty result and empty top_targets.
        let missing = store
            .query(Query {
                target: Some("ssh:does-not-exist".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(missing["summary"]["count"], 0);
        assert_eq!(missing["top_targets"], json!([]));
        assert_eq!(missing["calls"], json!([]));

        // call_details returns metadata needed for deep-link drawer hydration.
        let err_call_id = combined["calls"][0]["id"].as_i64().unwrap();
        let detail = store.call_details(err_call_id).unwrap().unwrap();
        assert_eq!(detail["id"], err_call_id);
        assert_eq!(detail["name"], "exec");
        assert_eq!(detail["status"], "error");
        assert_eq!(detail["target"], "ssh:prod-a");
        assert_eq!(detail["client"], "Claude Desktop");
        assert_eq!(detail["session_key"], c1.key);
        assert_eq!(detail["available"], true);
        assert_eq!(detail["command"], "systemctl restart nginx");
    }
}
