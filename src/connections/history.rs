use super::{Endpoint, MAX_ENDPOINTS, Preferences, Process, Snapshot};
use crate::storage::Store;
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};

pub(crate) fn migrate(db: &mut Connection) -> Result<()> {
    let version: u32 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        version <= 2,
        "This history database was created by a newer application."
    );
    let tx = db.transaction()?;
    tx.execute_batch("
        CREATE TABLE IF NOT EXISTS connection_scans(
            id INTEGER PRIMARY KEY,observed_at REAL NOT NULL,duration_ms INTEGER NOT NULL,
            endpoint_count INTEGER NOT NULL,complete INTEGER NOT NULL,diagnostic TEXT NOT NULL,
            interval_seconds INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS connection_scans_time ON connection_scans(observed_at);
        CREATE TABLE IF NOT EXISTS connection_observations(
            id INTEGER PRIMARY KEY,scan_id INTEGER NOT NULL REFERENCES connection_scans(id) ON DELETE CASCADE,
            observed_at REAL NOT NULL,pid INTEGER NOT NULL,created_ticks TEXT,name TEXT,path TEXT,
            protocol TEXT NOT NULL,local TEXT NOT NULL,remote TEXT,state TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS connections_time ON connection_observations(observed_at);
        CREATE INDEX IF NOT EXISTS connections_scan ON connection_observations(scan_id);
        PRAGMA user_version=2;
    ")?;
    tx.commit()?;
    Ok(())
}

#[derive(Clone, Debug)]
pub struct ConnectionQuery {
    pub start: f64,
    pub end: f64,
    pub search: String,
    pub protocol: Option<super::Protocol>,
    pub state: Option<String>,
    /// An incident's exact observed window, within start..end (which may add context).
    pub incident: Option<(f64, f64)>,
    pub limit: usize,
}
impl ConnectionQuery {
    pub fn range(start: f64, end: f64) -> Self {
        Self {
            start,
            end,
            search: String::new(),
            protocol: None,
            state: None,
            incident: None,
            limit: 200,
        }
    }
}
#[derive(Clone, Debug)]
pub struct ConnectionRow {
    pub process: Process,
    pub protocol: String,
    pub local: String,
    pub remote: Option<String>,
    pub state: String,
    pub first_seen: f64,
    pub last_seen: f64,
    pub observations: u32,
    pub during_incident: u32,
}
#[derive(Clone, Debug)]
pub struct ScanEvidence {
    pub observed_at: f64,
    pub duration_ms: u64,
    pub endpoint_count: u32,
    pub complete: bool,
    pub diagnostic: String,
    pub interval_seconds: u32,
}
#[derive(Clone, Debug, Default)]
pub struct ConnectionHistory {
    pub rows: Vec<ConnectionRow>,
    pub truncated: bool,
    pub retained_observations: u32,
    pub oldest_observation: Option<f64>,
    pub scans: Vec<ScanEvidence>,
    pub scan_count: u32,
}

impl Store {
    pub fn record_connections(&mut self, snapshot: &Snapshot, prefs: &Preferences) -> Result<()> {
        prefs.validate()?;
        ensure!(
            snapshot.observed_at.is_finite() && snapshot.observed_at >= 0.0,
            "Invalid connection observation time."
        );
        ensure!(
            snapshot.endpoints.len() <= MAX_ENDPOINTS,
            "Connection snapshot exceeds the endpoint limit."
        );
        let tx = self.db.transaction()?;
        tx.execute("INSERT INTO connection_scans(observed_at,duration_ms,endpoint_count,complete,diagnostic,interval_seconds) VALUES(?,?,?,?,?,?)",
            params![snapshot.observed_at,snapshot.duration_ms.min(i64::MAX as u64),snapshot.endpoints.len(),snapshot.complete,
                snapshot.warnings.join("\n").chars().take(4096).collect::<String>(), prefs.interval_seconds])?;
        let scan = tx.last_insert_rowid();
        {
            let mut insert = tx.prepare_cached("INSERT INTO connection_observations(scan_id,observed_at,pid,created_ticks,name,path,protocol,local,remote,state) VALUES(?,?,?,?,?,?,?,?,?,?)")?;
            for Endpoint {
                process,
                protocol,
                local,
                remote,
                state,
            } in &snapshot.endpoints
            {
                // An inaccessible lifetime must not inherit a cached name/path.
                let verified = process.created_ticks.is_some();
                insert.execute(params![
                    scan,
                    snapshot.observed_at,
                    process.pid,
                    process.created_ticks.map(|v| v.to_string()),
                    process.name.as_deref().filter(|_| verified),
                    process.path.as_deref().filter(|_| verified),
                    protocol.as_str(),
                    local.to_string(),
                    remote.map(|v| v.to_string()),
                    state
                ])?;
            }
        }
        prune(&tx, snapshot.observed_at, prefs)?;
        tx.commit()?;
        Ok(())
    }
    pub fn prune_connections(&mut self, at: f64, prefs: &Preferences) -> Result<()> {
        prefs.validate()?;
        let tx = self.db.transaction()?;
        prune(&tx, at, prefs)?;
        tx.commit()?;
        Ok(())
    }
    /// Deletes only inspector evidence, preserving settings and all health history.
    pub fn clear_connections(&mut self) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("DELETE FROM connection_observations", [])?;
        tx.execute("DELETE FROM connection_scans", [])?;
        tx.commit()?;
        Ok(())
    }
    pub fn connections(&self, query: &ConnectionQuery) -> Result<ConnectionHistory> {
        ensure!(
            query.start.is_finite() && query.end.is_finite() && query.end >= query.start,
            "Invalid connection history range."
        );
        let limit = query.limit.clamp(1, 500);
        let search: String = query.search.chars().take(160).collect();
        let (incident_start, incident_end) = query.incident.unwrap_or((f64::MAX, f64::MAX));
        let mut statement = self.db.prepare_cached("
            SELECT pid,created_ticks,name,path,protocol,local,remote,state,MIN(observed_at),MAX(observed_at),COUNT(*),
                   SUM(CASE WHEN observed_at>=?1 AND observed_at<=?2 THEN 1 ELSE 0 END)
            FROM connection_observations
            WHERE observed_at>=?3 AND observed_at<=?4
              AND (?5 IS NULL OR protocol=?5) AND (?6 IS NULL OR state=?6)
              AND (?7='' OR instr(lower(COALESCE(name,'')||' '||COALESCE(path,'')||' '||pid||' '||local||' '||COALESCE(remote,'')),lower(?7))>0)
            GROUP BY pid,created_ticks,name,path,protocol,local,remote,state,
                     CASE WHEN created_ticks IS NULL THEN scan_id ELSE 0 END
            ORDER BY MAX(observed_at) DESC, pid,local,remote LIMIT ?8")?;
        let mut rows = statement
            .query_map(
                params![
                    incident_start,
                    incident_end,
                    query.start,
                    query.end,
                    query.protocol.map(|p| p.as_str()),
                    query.state,
                    search,
                    limit + 1
                ],
                |r| {
                    Ok(ConnectionRow {
                        process: Process {
                            pid: r.get(0)?,
                            created_ticks: r
                                .get::<_, Option<String>>(1)?
                                .and_then(|v| v.parse().ok()),
                            name: r.get(2)?,
                            path: r.get(3)?,
                        },
                        protocol: r.get(4)?,
                        local: r.get(5)?,
                        remote: r.get(6)?,
                        state: r.get(7)?,
                        first_seen: r.get(8)?,
                        last_seen: r.get(9)?,
                        observations: r.get(10)?,
                        during_incident: r.get(11)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        let (retained_observations, oldest_observation) = self.db.query_row(
            "SELECT COUNT(*),MIN(observed_at) FROM connection_observations",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut statement = self.db.prepare_cached("SELECT observed_at,duration_ms,endpoint_count,complete,diagnostic,interval_seconds FROM connection_scans WHERE observed_at>=? AND observed_at<=? ORDER BY observed_at DESC LIMIT 120")?;
        let scans = statement
            .query_map(params![query.start, query.end], |r| {
                Ok(ScanEvidence {
                    observed_at: r.get(0)?,
                    duration_ms: r.get(1)?,
                    endpoint_count: r.get(2)?,
                    complete: r.get(3)?,
                    diagnostic: r.get(4)?,
                    interval_seconds: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let scan_count = self.db.query_row(
            "SELECT COUNT(*) FROM connection_scans WHERE observed_at>=? AND observed_at<=?",
            params![query.start, query.end],
            |r| r.get(0),
        )?;
        Ok(ConnectionHistory {
            rows,
            truncated,
            retained_observations,
            oldest_observation,
            scans,
            scan_count,
        })
    }
    /// Raw ICMP evidence next to endpoint observations. No synthetic app latency.
    pub fn quality_evidence(&self, start: f64, end: f64) -> Result<Vec<crate::model::Sample>> {
        let mut statement = self.db.prepare_cached("SELECT evidence FROM samples WHERE checked_at>=? AND checked_at<=? ORDER BY checked_at DESC LIMIT 120")?;
        let json = statement
            .query_map(params![start, end], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        json.into_iter()
            .map(|v| Ok(serde_json::from_str(&v)?))
            .collect()
    }
}
fn prune(db: &Connection, at: f64, prefs: &Preferences) -> Result<()> {
    db.execute(
        "DELETE FROM connection_scans WHERE observed_at<?",
        [at - prefs.retention_days as f64 * 86400.0],
    )?;
    // Delete complete oldest scans to avoid calling a partially retained scan complete.
    db.execute(
        "DELETE FROM connection_scans WHERE id IN (
        SELECT scan_id FROM connection_observations WHERE id <= COALESCE((
            SELECT id FROM connection_observations ORDER BY id DESC LIMIT 1 OFFSET ?),-1))",
        [prefs.max_observations],
    )?;
    db.execute("DELETE FROM connection_scans WHERE id <= COALESCE((SELECT id FROM connection_scans ORDER BY id DESC LIMIT 1 OFFSET ?),-1)",[prefs.max_observations])?;
    Ok(())
}
