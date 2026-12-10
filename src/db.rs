use anyhow::{anyhow, Result};
use rusqlite::{params, types::Value as SqlValue, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;

use crate::embed::Embedder;
use crate::log::log;

pub type BackfillCounts = (usize, usize, usize);
pub type Taxonomy = BTreeMap<String, BTreeMap<String, i64>>;

#[derive(Default)]
struct BackfillLogState {
    embed_err_logged: bool,
    vec_err_logged: bool,
}

/// Typed domain errors for `MemPalace` storage operations.
#[derive(Debug)]
#[allow(dead_code)] // Variants consumed by Phase 31 MCP/CLI error mapping
pub enum PalaceError {
    DrawerNotFound(String),
    PalaceLocked(String),
    InvalidInput(String),
    EmbedderMismatch { expected: String, actual: String },
    Other(anyhow::Error),
}

impl std::fmt::Display for PalaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DrawerNotFound(id) => write!(f, "DrawerNotFound: {id}"),
            Self::PalaceLocked(msg) => write!(f, "PalaceLocked: {msg}"),
            Self::InvalidInput(msg) => write!(f, "InvalidInput: {msg}"),
            Self::EmbedderMismatch { expected, actual } => write!(
                f,
                "EmbedderMismatch: palace was embedded with {expected}, but current embedder is {actual}"
            ),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PalaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(e) => Some(e.as_ref()),
            Self::DrawerNotFound(_)
            | Self::PalaceLocked(_)
            | Self::InvalidInput(_)
            | Self::EmbedderMismatch { .. } => None,
        }
    }
}

/// Ranking mode for search queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortMode {
    #[default]
    Relevance,
    Recency,
    Hybrid,
}

impl SortMode {
    #[cfg(test)]
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "recency" => Self::Recency,
            "hybrid" => Self::Hybrid,
            _ => Self::Relevance,
        }
    }
}

/// Typed search request passed to `Database::search_typed`.
#[derive(Debug, Clone, Default)]
pub struct SearchQuery<'a> {
    pub query: &'a str,
    pub limit: usize,
    pub offset: usize,
    pub wing: Option<&'a str>,
    pub room: Option<&'a str>,
    pub filed_after: Option<&'a str>,
    pub filed_before: Option<&'a str>,
    pub source_file: Option<&'a str>,
    pub max_distance: Option<f64>,
    pub sort_by: SortMode,
    pub include_expired: bool,
}

/// Single search hit returned by `Database::search_typed`.
#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub id: String,
    pub wing: String,
    pub room: String,
    pub content: String,
    pub filed_at: String,
    pub source_file: Option<String>,
    pub rank: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub similarity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub possibly_superseded_by: Option<String>,
}

/// Paginated search response returned by `Database::search_typed`.
#[derive(Debug, Clone, Serialize)]
pub struct SearchResponse {
    pub results: Vec<SearchHit>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
}

/// Audit log entry stored in the palace `SQLite` `audit_log` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)] // Consumed by Phase 31 MCP wal_log migration
pub struct AuditEntry {
    pub timestamp: u64,
    pub datetime: String,
    pub operation: String,
    pub params: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Vec0Health {
    pub drawer_count: i64,
    pub embedded_count: i64,
    pub gap: i64,
    pub gap_pct: f64,
    pub vector_disabled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DuplicateMatch {
    pub id: String,
    pub wing: String,
    pub room: String,
    pub content: String,
    pub similarity: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DuplicateCheckResult {
    pub is_duplicate: bool,
    pub matches: Vec<DuplicateMatch>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CheckpointItem {
    #[serde(default)]
    pub wing: String,
    #[serde(default)]
    pub room: String,
    #[serde(default)]
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckpointAdded {
    pub index: usize,
    pub id: String,
    pub wing: String,
    pub room: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckpointDuplicate {
    pub index: usize,
    pub wing: String,
    pub room: String,
    #[serde(rename = "match")]
    pub matched: Option<DuplicateMatch>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckpointError {
    pub index: usize,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckpointResult {
    pub added: Vec<CheckpointAdded>,
    pub duplicates: Vec<CheckpointDuplicate>,
    pub errors: Vec<CheckpointError>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteBySourceResult {
    pub success: bool,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PurgeExpiredResult {
    pub success: bool,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purged: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncSourceItem {
    pub id: String,
    pub source_file: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncSourcesResult {
    pub success: bool,
    pub apply: bool,
    pub kept: usize,
    pub missing: usize,
    pub unresolved: Vec<SyncSourceItem>,
    pub gitignored: usize,
    pub deleted: usize,
    pub missing_sample: Vec<SyncSourceItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiaryEntry {
    pub date: String,
    pub timestamp: String,
    pub topic: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiaryEntriesResult {
    pub entries: Vec<DiaryEntry>,
    pub total: i64,
    pub showing: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TraverseEntry {
    pub room: String,
    pub wings: Vec<String>,
    pub count: i64,
    pub hop: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum TraverseResult {
    Found {
        start_room: String,
        connections: Vec<TraverseEntry>,
        rooms_visited: i64,
    },
    NotFound {
        error: String,
        suggestions: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct TunnelMatch {
    pub room: String,
    pub wings: Vec<String>,
    pub count: i64,
    pub recent: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindTunnelsResult {
    pub tunnels: Vec<TunnelMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wing_a: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wing_b: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TopTunnel {
    pub room: String,
    pub wings: Vec<String>,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GraphStats {
    pub total_rooms: i64,
    pub total_wings: i64,
    pub total_drawers: i64,
    pub tunnel_rooms: i64,
    pub total_edges: i64,
    pub rooms_per_wing: BTreeMap<String, i64>,
    pub top_tunnels: Vec<TopTunnel>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentDrawer {
    pub id: String,
    pub wing: String,
    pub room: String,
    pub content: String,
    pub filed_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportedTriple {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_closet: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportKgResult {
    pub triples: Vec<ExportedTriple>,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct IntegrityCounts {
    pub drawers: i64,
    pub fts_rows: i64,
    pub embedded: i64,
    pub triples: i64,
    pub tunnels: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IntegrityReport {
    pub healthy: bool,
    pub counts: IntegrityCounts,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExplicitTunnel {
    pub id: String,
    pub source_wing: String,
    pub source_room: String,
    pub target_wing: String,
    pub target_room: String,
    pub label: String,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListTunnelsResult {
    pub tunnels: Vec<ExplicitTunnel>,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FollowedTunnel {
    pub source_wing: String,
    pub source_room: String,
    pub target_wing: String,
    pub target_room: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FollowTunnelsResult {
    pub wing: String,
    pub room: String,
    pub tunnels: Vec<FollowedTunnel>,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct DrawerDetail {
    pub id: String,
    pub wing: String,
    pub room: String,
    pub content: String,
    pub source_file: Option<String>,
    pub filed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DrawerSummary {
    pub id: String,
    pub wing: String,
    pub room: String,
    pub content_preview: String,
    pub source_file: Option<String>,
    pub filed_at: Option<String>,
    pub authored_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListDrawersResult {
    pub drawers: Vec<DrawerSummary>,
    pub total: i64,
    pub limit: usize,
    pub offset: usize,
}

/// Internal row returned by FTS and vector queries (includes `expired` from SQL).
#[derive(Clone)]
struct RawHit {
    id: String,
    wing: String,
    room: String,
    content: String,
    filed_at: String,
    source_file: Option<String>,
    score: f64,
    expired: bool,
}

struct SearchFilters {
    sql: String,
    params: Vec<SqlValue>,
}

#[allow(clippy::cast_precision_loss)] // Counts/indices are well below 2^52
fn usize_to_f64(n: usize) -> f64 {
    n as f64
}

#[allow(clippy::cast_precision_loss)] // Drawer counts are well below 2^52
fn gap_pct(gap: i64, total: i64) -> f64 {
    if total > 0 {
        (gap as f64 / total as f64) * 100.0
    } else {
        0.0
    }
}

pub struct Database {
    pub conn: Connection,
    pub vector_disabled: bool,
    /// Palace directory this connection was opened against.
    pub dir: String,
}

impl Database {
    /// Open a palace. Does NOT acquire the process writer flock — the lock
    /// is taken per mutating operation (see `lock::try_acquire` and the
    /// MCP server's `MUTATING_TOOLS`), so a resident server never starves
    /// CLI writers. WAL + `busy_timeout` serialize concurrent writers.
    pub fn open(dir: &str) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let db_path = Path::new(dir).join("palace.db");
        let conn = Connection::open(&db_path)?;

        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=OFF;",
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;

        let mut db = Self {
            conn,
            vector_disabled: false,
            dir: dir.to_string(),
        };
        db.create_tables()?;
        db.probe_vec0_health();
        Ok(db)
    }

    fn create_tables(&self) -> Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS drawers (
                id TEXT PRIMARY KEY,
                wing TEXT NOT NULL,
                room TEXT NOT NULL,
                content TEXT NOT NULL,
                source_file TEXT,
                added_by TEXT,
                filed_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS drawers_fts USING fts5(
                content, wing, room,
                content='drawers',
                content_rowid='rowid'
            );

            CREATE TRIGGER IF NOT EXISTS drawers_ai AFTER INSERT ON drawers BEGIN
                INSERT INTO drawers_fts(rowid, content, wing, room)
                VALUES (new.rowid, new.content, new.wing, new.room);
            END;

            CREATE TRIGGER IF NOT EXISTS drawers_ad AFTER DELETE ON drawers BEGIN
                INSERT INTO drawers_fts(drawers_fts, rowid, content, wing, room)
                VALUES ('delete', old.rowid, old.content, old.wing, old.room);
            END;

            CREATE TABLE IF NOT EXISTS triples (
                id TEXT PRIMARY KEY,
                subject TEXT NOT NULL,
                predicate TEXT NOT NULL,
                object TEXT NOT NULL,
                valid_from DATETIME,
                valid_until DATETIME,
                source_closet TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_drawers_wing ON drawers(wing);
            CREATE INDEX IF NOT EXISTS idx_drawers_room ON drawers(room);
            CREATE INDEX IF NOT EXISTS idx_drawers_wing_room ON drawers(wing, room);
            CREATE INDEX IF NOT EXISTS idx_drawers_filed_at ON drawers(filed_at DESC);
            CREATE INDEX IF NOT EXISTS idx_triples_subject ON triples(subject);
            CREATE INDEX IF NOT EXISTS idx_triples_predicate ON triples(predicate);
            CREATE INDEX IF NOT EXISTS idx_triples_object ON triples(object);",
        )?;

        self.create_aux_tables()?;
        self.migrate_columns()?;
        Ok(())
    }

    fn create_aux_tables(&self) -> Result<()> {
        // vec0 table — ignore if sqlite-vec not loaded
        let _ = self.conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS vec_drawers USING vec0(embedding float[384]);",
        );

        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS vec_embedded (rowid INTEGER PRIMARY KEY);

            CREATE TABLE IF NOT EXISTS sync_state (
                source TEXT PRIMARY KEY,
                last_time_updated INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS tunnels (
                id TEXT PRIMARY KEY,
                source_wing TEXT NOT NULL,
                source_room TEXT NOT NULL,
                target_wing TEXT NOT NULL,
                target_room TEXT NOT NULL,
                label TEXT DEFAULT '',
                source_drawer_id TEXT,
                target_drawer_id TEXT,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS hallways (
                id TEXT PRIMARY KEY,
                wing TEXT NOT NULL,
                entity_a TEXT NOT NULL,
                entity_b TEXT NOT NULL,
                co_occurrence_count INTEGER NOT NULL DEFAULT 1,
                rooms TEXT,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(wing, entity_a, entity_b)
            );

            CREATE TABLE IF NOT EXISTS palace_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp INTEGER NOT NULL,
                datetime TEXT NOT NULL,
                operation TEXT NOT NULL,
                params TEXT NOT NULL
            );",
        )?;
        Ok(())
    }

    fn migrate_columns(&self) -> Result<()> {
        Self::ensure_column(&self.conn, "triples", "source_file", "TEXT")?;
        Self::ensure_column(&self.conn, "triples", "source_drawer_id", "TEXT")?;
        Self::ensure_column(&self.conn, "drawers", "authored_at", "DATETIME")?;
        Self::ensure_column(&self.conn, "drawers", "expires_at", "DATETIME")?;
        Self::ensure_column(&self.conn, "drawers", "last_modified", "DATETIME")?;
        let _ = self.conn.execute(
            "UPDATE drawers SET authored_at = filed_at WHERE authored_at IS NULL",
            [],
        );
        let _ = self.conn.execute(
            "UPDATE drawers SET last_modified = filed_at WHERE last_modified IS NULL",
            [],
        );
        Ok(())
    }

    fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let exists = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|name| name == column);
        if !exists {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
                [],
            )?;
        }
        Ok(())
    }

    // ── palace_meta & audit_log ───────────────────────────────────────────────

    /// Record embedder model + dimensions if absent, or verify they match what
    /// this palace was previously embedded with.
    #[allow(dead_code)] // Wired at startup in Phase 31
    pub fn check_or_record_embedder(&self, model: &str, dims: usize) -> Result<()> {
        let recorded_model: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM palace_meta WHERE key = 'embedder_model'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let recorded_dims: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM palace_meta WHERE key = 'embedder_dims'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let dims_str = dims.to_string();

        match (recorded_model, recorded_dims) {
            (None, None) => {
                self.conn.execute(
                    "INSERT INTO palace_meta (key, value) VALUES ('embedder_model', ?1)",
                    params![model],
                )?;
                self.conn.execute(
                    "INSERT INTO palace_meta (key, value) VALUES ('embedder_dims', ?1)",
                    params![dims_str],
                )?;
                Ok(())
            }
            (Some(m), Some(d)) if m == model && d == dims_str => Ok(()),
            (m, d) => {
                let exp_m = m.unwrap_or_else(|| "unknown".to_string());
                let exp_d = d.unwrap_or_else(|| "unknown".to_string());
                Err(PalaceError::EmbedderMismatch {
                    expected: format!("{exp_m} ({exp_d}d)"),
                    actual: format!("{model} ({dims_str}d)"),
                }
                .into())
            }
        }
    }

    /// Append a redacted audit record to the palace-scoped `audit_log` table.
    #[allow(dead_code)] // Wired into MCP write handlers in Phase 31
    pub fn log_audit(&self, operation: &str, params_val: &Value) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let datetime = crate::wal::format_ts(ts);
        let safe_params = crate::wal::redact_params(params_val);
        let params_json = serde_json::to_string(&safe_params).unwrap_or_else(|_| "{}".to_string());
        let ts_i64 = i64::try_from(ts).unwrap_or(i64::MAX);
        if let Err(e) = self.conn.execute(
            "INSERT INTO audit_log (timestamp, datetime, operation, params) VALUES (?1, ?2, ?3, ?4)",
            params![ts_i64, datetime, operation, params_json],
        ) {
            log!("warn", "audit_log insert failed: {e}");
        }
    }

    /// Read the most recent `limit` audit entries (newest first).
    #[allow(dead_code)] // Wired into MCP wal_log handler in Phase 31
    pub fn read_audit_log(&self, limit: usize) -> Vec<AuditEntry> {
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT timestamp, datetime, operation, params
             FROM audit_log ORDER BY id DESC LIMIT ?1",
        ) else {
            return vec![];
        };
        stmt.query_map(params![lim], |r| {
            let ts_i64: i64 = r.get(0)?;
            let datetime: String = r.get(1)?;
            let operation: String = r.get(2)?;
            let params_str: String = r.get(3)?;
            let parsed = serde_json::from_str(&params_str).unwrap_or(Value::Null);
            Ok(AuditEntry {
                timestamp: u64::try_from(ts_i64).unwrap_or(0),
                datetime,
                operation,
                params: parsed,
            })
        })
        .map(|iter| iter.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }

    // ── drawer count ──────────────────────────────────────────────────────────

    pub fn get_drawer_count(&self) -> i64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM drawers", [], |r| r.get(0))
            .unwrap_or(0)
    }

    /// Live (non-expired) drawer count for status/taxonomy-style reads.
    pub fn get_live_drawer_count(&self) -> i64 {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM drawers WHERE expires_at IS NULL OR expires_at > datetime('now')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    // ── sync state ────────────────────────────────────────────────────────────

    /// Get the stored content of a drawer by id, or None if absent.
    /// Used by importers to skip re-upserting byte-identical sessions.
    pub fn get_drawer_content(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT content FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    }

    /// Get the last imported timestamp for a sync source.
    /// Returns 0 if never imported.
    pub fn get_sync_state(&self, source: &str) -> i64 {
        self.conn
            .query_row(
                "SELECT last_time_updated FROM sync_state WHERE source = ?1",
                params![source],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    /// Record the last imported timestamp for a sync source.
    pub fn set_sync_state(&self, source: &str, last_time_updated: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sync_state (source, last_time_updated) VALUES (?1, ?2)",
            params![source, last_time_updated],
        )?;
        Ok(())
    }

    // ── vec0 health probe ──────────────────────────────────────────────────────

    /// Probe vector index health. Compares drawer count against embedded count.
    /// Syncs `vec_embedded` from `vec_drawers_rowids` first, then checks.
    /// If divergence exceeds 5%, sets `vector_disabled` and logs a warning.
    fn probe_vec0_health(&mut self) {
        let drawer_count = self.get_drawer_count();
        if drawer_count == 0 {
            return;
        }

        // Sync shadow table from actual vec0 index before counting
        let _ = self.conn.execute_batch(
            "INSERT OR IGNORE INTO vec_embedded(rowid)
             SELECT rowid FROM vec_drawers_rowids;",
        );

        let embedded_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM vec_embedded", [], |r| r.get(0))
            .unwrap_or(0);

        if embedded_count == 0 {
            self.vector_disabled = true;
            log!(
                "warn",
                "vec0 health: 0/{drawer_count} drawers embedded — vector search disabled"
            );
            return;
        }

        let gap = (drawer_count - embedded_count).max(0);
        let pct = gap_pct(gap, drawer_count);

        if pct > 5.0 {
            self.vector_disabled = true;
            log!(
                "warn",
                "vec0 health: {embedded_count}/{drawer_count} embedded ({pct:.1}% gap) — vector search disabled"
            );
        } else {
            self.vector_disabled = false;
        }
    }

    /// Get the health status of the vector index.
    pub fn vec0_health(&self) -> Vec0Health {
        // Sync shadow table from actual vec0 index first
        let _ = self.conn.execute_batch(
            "INSERT OR IGNORE INTO vec_embedded(rowid)
             SELECT rowid FROM vec_drawers_rowids;",
        );

        let drawer_count = self.get_drawer_count();
        let embedded_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM vec_embedded", [], |r| r.get(0))
            .unwrap_or(0);
        let gap = (drawer_count - embedded_count).max(0);
        let pct = gap_pct(gap, drawer_count);
        Vec0Health {
            drawer_count,
            embedded_count,
            gap,
            gap_pct: pct,
            vector_disabled: self.vector_disabled,
        }
    }

    // ── wing / room queries ───────────────────────────────────────────────────

    pub fn get_wing_counts(&self) -> Result<BTreeMap<String, i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT wing, COUNT(*) FROM drawers WHERE expires_at IS NULL OR expires_at > datetime('now') GROUP BY wing")?;
        let mut counts = BTreeMap::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            counts.insert(row.get(0)?, row.get(1)?);
        }
        Ok(counts)
    }

    pub fn get_room_counts(&self, wing_filter: Option<&str>) -> Result<BTreeMap<String, i64>> {
        let mut counts = BTreeMap::new();
        if let Some(wing) = wing_filter {
            let mut stmt = self
                .conn
                .prepare("SELECT room, COUNT(*) FROM drawers WHERE wing = ?1 AND (expires_at IS NULL OR expires_at > datetime('now')) GROUP BY room")?;
            let mut rows = stmt.query(params![wing])?;
            while let Some(row) = rows.next()? {
                counts.insert(row.get(0)?, row.get(1)?);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT room, COUNT(*) FROM drawers WHERE expires_at IS NULL OR expires_at > datetime('now') GROUP BY room")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                counts.insert(row.get(0)?, row.get(1)?);
            }
        }
        Ok(counts)
    }

    pub fn get_taxonomy(&self) -> Result<Taxonomy> {
        let mut stmt = self
            .conn
            .prepare("SELECT wing, room, COUNT(*) FROM drawers WHERE expires_at IS NULL OR expires_at > datetime('now') GROUP BY wing, room")?;
        let mut root = Taxonomy::new();
        let mut rows = stmt.query([])?;
        while let Some(rec) = rows.next()? {
            let wing: String = rec.get(0)?;
            let room_name: String = rec.get(1)?;
            let count: i64 = rec.get(2)?;
            root.entry(wing).or_default().insert(room_name, count);
        }
        Ok(root)
    }

    // ── embedding ─────────────────────────────────────────────────────────────

    /// Backfill embeddings for all drawers that don't have one yet.
    /// Returns `(total, embedded, failed)` counts.
    ///
    /// Note: vec0 virtual tables don't support reliable rowid point-lookups for
    /// existence checks. We use a regular shadow table `vec_embedded` to track
    /// which rowids have been indexed, and embed everything missing from it.
    pub fn backfill_embeddings(&self, embedder: &Embedder) -> Result<BackfillCounts> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS vec_embedded (rowid INTEGER PRIMARY KEY);",
        )?;
        let _ = self.conn.execute_batch(
            "INSERT OR IGNORE INTO vec_embedded(rowid)
             SELECT rowid FROM vec_drawers_rowids;",
        );

        let mut stmt = self.conn.prepare(
            "SELECT d.rowid, d.content FROM drawers d
             WHERE d.rowid NOT IN (SELECT rowid FROM vec_embedded)
             ORDER BY d.rowid ASC",
        )?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .filter_map(Result::ok)
            .collect();

        let total = rows.len();
        let (mut ok_count, mut failed) = (0usize, 0usize);
        let mut log_state = BackfillLogState::default();

        for (i, (rowid, content)) in rows.iter().enumerate() {
            if self.embed_backfill_row(*rowid, content, embedder, &mut log_state) {
                ok_count += 1;
            } else {
                failed += 1;
            }
            if (i + 1) % 500 == 0 {
                log!(
                    "info",
                    "backfill: {}/{total} (embedded={ok_count} failed={failed})",
                    i + 1
                );
            }
        }

        log!(
            "info",
            "backfill done: total={total} embedded={ok_count} failed={failed}"
        );
        Ok((total, ok_count, failed))
    }

    fn embed_backfill_row(
        &self,
        rowid: i64,
        content: &str,
        embedder: &Embedder,
        log_state: &mut BackfillLogState,
    ) -> bool {
        let Some(vec_bytes) = embedder.embed(content) else {
            if !log_state.embed_err_logged {
                log!("warn", "[backfill] embed() returned None (rowid={rowid})");
                log_state.embed_err_logged = true;
            }
            return false;
        };
        match self.add_embedding(rowid, &vec_bytes) {
            Ok(()) => {
                self.mark_embedded(rowid);
                true
            }
            Err(e) => {
                if !log_state.vec_err_logged {
                    log!(
                        "warn",
                        "[backfill] add_embedding error (rowid={rowid}): {e}"
                    );
                    log_state.vec_err_logged = true;
                }
                false
            }
        }
    }

    /// Mark a drawer as embedded (called from `add_drawer` to keep shadow table in sync).
    fn mark_embedded(&self, rowid: i64) {
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO vec_embedded(rowid) VALUES (?1)",
            params![rowid],
        );
    }

    pub fn add_embedding(&self, rowid: i64, vec_bytes: &[u8]) -> Result<()> {
        // vec0 doesn't support INSERT OR REPLACE — delete first, then insert
        let _ = self
            .conn
            .execute("DELETE FROM vec_drawers WHERE rowid = ?1", params![rowid]);
        self.conn.execute(
            "INSERT INTO vec_drawers(rowid, embedding) VALUES (?1, ?2)",
            params![rowid, vec_bytes],
        )?;
        Ok(())
    }

    // ── search ────────────────────────────────────────────────────────────────

    /// Unified typed search pipeline (FTS relevance, FTS recency, or Hybrid RRF).
    #[allow(clippy::unnecessary_wraps)] // Public API returns Result for forward compatibility
    pub fn search_typed(
        &self,
        q: &SearchQuery<'_>,
        embedder: Option<&Embedder>,
    ) -> Result<SearchResponse> {
        let limit = q.limit.clamp(1, 1000);
        let mut resp = match (self.vector_disabled, q.sort_by, embedder) {
            (_, SortMode::Recency, _) => self.search_fts_unified(q, limit, true),
            (false, SortMode::Relevance | SortMode::Hybrid, Some(emb)) => {
                self.search_hybrid_unified(q, limit, emb)
            }
            _ => self.search_fts_unified(q, limit, false),
        };
        if Self::contradiction_annotation_enabled() {
            annotate_contradictions(&mut resp.results);
        }
        Ok(resp)
    }

    // Test-only legacy shim; all production callers use `search_typed`.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments, dead_code)]
    pub fn search(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        wing: Option<&str>,
        room: Option<&str>,
        filed_after: Option<&str>,
        filed_before: Option<&str>,
        embedder: Option<&Embedder>,
        sort_by: &str,
    ) -> Result<Value> {
        self.search_filtered(
            query,
            limit,
            offset,
            wing,
            room,
            filed_after,
            filed_before,
            None,
            0.0,
            embedder,
            sort_by,
            false,
        )
    }

    /// Search with `source_file` filter and optional vector distance cutoff (test-only shim).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        wing: Option<&str>,
        room: Option<&str>,
        filed_after: Option<&str>,
        filed_before: Option<&str>,
        source_file: Option<&str>,
        max_distance: f64,
        embedder: Option<&Embedder>,
        sort_by: &str,
        include_expired: bool,
    ) -> Result<Value> {
        let q = SearchQuery {
            query,
            limit,
            offset,
            wing,
            room,
            filed_after,
            filed_before,
            source_file,
            max_distance: (max_distance > 0.0).then_some(max_distance),
            sort_by: SortMode::parse(sort_by),
            include_expired,
        };
        let resp = self.search_typed(&q, embedder)?;
        Ok(serde_json::to_value(resp)?)
    }

    // ── filter clause builder (shared by all search functions) ─────────────────

    fn expires_clause(include_expired: bool) -> &'static str {
        if include_expired {
            ""
        } else {
            " AND (d.expires_at IS NULL OR d.expires_at > datetime('now'))"
        }
    }

    fn contradiction_annotation_enabled() -> bool {
        std::env::var("MEMPALACE_CONTRADICTION_ANNOTATION").map_or(true, |v| v != "0")
    }

    /// Builds `AND d.wing = ?N AND d.room = ?M` clauses and collects param values.
    /// Returns `(sql_fragment, filter_params)` where `sql_fragment` is empty when
    /// both `wing` and `room` are `None`.
    fn build_filter_clause(
        wing: Option<&str>,
        room: Option<&str>,
        idx_start: usize,
    ) -> (String, Vec<SqlValue>) {
        let mut sql = String::new();
        let mut params = Vec::new();
        let mut idx = idx_start;
        if let Some(w) = wing {
            let _ = write!(sql, " AND d.wing = ?{idx}");
            params.push(SqlValue::Text(w.to_string()));
            idx += 1;
        }
        if let Some(r) = room {
            let _ = write!(sql, " AND d.room = ?{idx}");
            params.push(SqlValue::Text(r.to_string()));
        }
        (sql, params)
    }

    /// Build date-range filter clauses. Returns `(sql_fragment, params)`.
    fn build_date_clause(
        filed_after: Option<&str>,
        filed_before: Option<&str>,
        idx_start: usize,
    ) -> (String, Vec<SqlValue>) {
        let mut sql = String::new();
        let mut params = Vec::new();
        let mut idx = idx_start;
        if let Some(after) = filed_after {
            let _ = write!(sql, " AND d.filed_at >= ?{idx}");
            params.push(SqlValue::Text(after.to_string()));
            idx += 1;
        }
        if let Some(before) = filed_before {
            let _ = write!(sql, " AND d.filed_at <= ?{idx}");
            params.push(SqlValue::Text(before.to_string()));
        }
        (sql, params)
    }

    fn build_search_filters(q: &SearchQuery<'_>, idx_start: usize) -> SearchFilters {
        let (mut sql, mut params) = Self::build_filter_clause(q.wing, q.room, idx_start);
        let (date_sql, date_params) =
            Self::build_date_clause(q.filed_after, q.filed_before, idx_start + params.len());
        sql.push_str(&date_sql);
        params.extend(date_params);
        if let Some(sf) = q.source_file {
            let idx = idx_start + params.len();
            let _ = write!(sql, " AND d.source_file = ?{idx}");
            params.push(SqlValue::Text(sf.to_string()));
        }
        sql.push_str(Self::expires_clause(q.include_expired));
        SearchFilters { sql, params }
    }

    fn map_raw_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawHit> {
        Ok(RawHit {
            id: row.get(0)?,
            wing: row.get(1)?,
            room: row.get(2)?,
            content: row.get(3)?,
            filed_at: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            source_file: row.get(5)?,
            score: row.get(6)?,
            expired: row.get(7)?,
        })
    }

    fn count_fts_matches(&self, safe_query: &str, filters: &SearchFilters) -> usize {
        let count_sql = format!(
            "SELECT COUNT(*) FROM drawers_fts
             JOIN drawers d ON drawers_fts.rowid = d.rowid
             WHERE drawers_fts MATCH ?1{}",
            filters.sql
        );
        let mut count_params = vec![SqlValue::Text(safe_query.to_string())];
        count_params.extend(filters.params.iter().cloned());
        let total_i64: i64 = self
            .conn
            .prepare(&count_sql)
            .ok()
            .and_then(|mut s| {
                s.query_row(rusqlite::params_from_iter(count_params.iter()), |r| {
                    r.get(0)
                })
                .ok()
            })
            .unwrap_or(0);
        usize::try_from(total_i64).unwrap_or(0)
    }

    fn search_fts_unified(
        &self,
        q: &SearchQuery<'_>,
        limit: usize,
        recency: bool,
    ) -> SearchResponse {
        let safe_query = sanitize_fts_query(q.query);
        let filters = Self::build_search_filters(q, 2);
        let total = self.count_fts_matches(&safe_query, &filters);

        let order = if recency {
            "COALESCE(d.authored_at, d.filed_at) DESC"
        } else {
            "rank, COALESCE(d.authored_at, d.filed_at) DESC, d.id ASC"
        };
        let score_col = if recency { "0.0" } else { "rank" };
        let sql = format!(
            "SELECT d.id, d.wing, d.room, d.content, d.filed_at, d.source_file, {score_col},
                    (d.expires_at IS NOT NULL AND d.expires_at <= datetime('now'))
             FROM drawers_fts
             JOIN drawers d ON drawers_fts.rowid = d.rowid
             WHERE drawers_fts MATCH ?1{}
             ORDER BY {order} LIMIT {limit} OFFSET {}",
            filters.sql, q.offset
        );

        let Ok(mut stmt) = self.conn.prepare(&sql) else {
            return SearchResponse {
                results: vec![],
                total: 0,
                limit,
                offset: q.offset,
            };
        };

        let mut all_params = vec![SqlValue::Text(safe_query)];
        all_params.extend(filters.params);

        let raw_hits: Vec<RawHit> = stmt
            .query_map(
                rusqlite::params_from_iter(all_params.iter()),
                Self::map_raw_hit,
            )
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        let results = raw_hits
            .into_iter()
            .map(|h| SearchHit {
                id: h.id,
                wing: h.wing,
                room: h.room,
                content: h.content,
                filed_at: h.filed_at,
                source_file: h.source_file,
                rank: h.score,
                distance: None,
                similarity: None,
                expired: (q.include_expired && h.expired).then_some(true),
                possibly_superseded_by: None,
            })
            .collect();

        SearchResponse {
            results,
            total,
            limit,
            offset: q.offset,
        }
    }

    fn fts_search_raw(&self, fetch: usize, q: &SearchQuery<'_>) -> Vec<RawHit> {
        let safe_query = sanitize_fts_query(q.query);
        let filters = Self::build_search_filters(q, 2);
        let sql = format!(
            "SELECT d.id, d.wing, d.room, d.content, d.filed_at, d.source_file, rank,
                    (d.expires_at IS NOT NULL AND d.expires_at <= datetime('now'))
             FROM drawers_fts
             JOIN drawers d ON drawers_fts.rowid = d.rowid
             WHERE drawers_fts MATCH ?1{}
             ORDER BY rank LIMIT {fetch}",
            filters.sql
        );

        let Ok(mut stmt) = self.conn.prepare(&sql) else {
            return vec![];
        };

        let mut all_params = vec![SqlValue::Text(safe_query)];
        all_params.extend(filters.params);

        stmt.query_map(
            rusqlite::params_from_iter(all_params.iter()),
            Self::map_raw_hit,
        )
        .map(|iter| iter.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }

    fn vector_search_raw(
        &self,
        vec_bytes: &[u8],
        fetch: usize,
        q: &SearchQuery<'_>,
    ) -> Vec<RawHit> {
        let filters = Self::build_search_filters(q, 2);
        let sql = format!(
            "SELECT d.id, d.wing, d.room, d.content, d.filed_at, d.source_file, v.distance,
                    (d.expires_at IS NOT NULL AND d.expires_at <= datetime('now'))
             FROM vec_drawers v
             JOIN drawers d ON v.rowid = d.rowid
             WHERE v.embedding MATCH ?1 AND k = {fetch}{}
             ORDER BY v.distance",
            filters.sql
        );

        let Ok(mut stmt) = self.conn.prepare(&sql) else {
            return vec![];
        };

        let mut all_params = vec![SqlValue::Blob(vec_bytes.to_vec())];
        all_params.extend(filters.params);

        stmt.query_map(
            rusqlite::params_from_iter(all_params.iter()),
            Self::map_raw_hit,
        )
        .map(|iter| iter.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }

    fn search_hybrid_unified(
        &self,
        q: &SearchQuery<'_>,
        limit: usize,
        embedder: &Embedder,
    ) -> SearchResponse {
        let fetch = limit * 8;
        let mut vec_hits = embedder
            .embed(q.query)
            .map(|vb| self.vector_search_raw(&vb, fetch, q))
            .unwrap_or_default();

        retain_by_max_distance(&mut vec_hits, q.max_distance);

        let fts_hits = self.fts_search_raw(fetch, q);
        if vec_hits.is_empty() && fts_hits.is_empty() {
            return SearchResponse {
                results: vec![],
                total: 0,
                limit,
                offset: q.offset,
            };
        }

        let (mut scores, meta) = fuse_rrf_hits(vec_hits, fts_hits);
        if q.sort_by == SortMode::Hybrid {
            apply_recency_boost(&mut scores, &meta);
        }
        apply_keyword_and_phrase_boost(q.query, &mut scores, &meta);
        rank_and_paginate_hits(scores, &meta, q.offset, limit, q.include_expired)
    }

    /// Current unix timestamp in seconds (for recency decay).
    fn now_epoch_secs() -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
    }

    fn recency_half_life() -> f64 {
        std::env::var("MEMPALACE_RECENCY_HALF_LIFE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(86400.0) // 24 hours
    }

    fn recency_weight() -> f64 {
        std::env::var("MEMPALACE_RECENCY_WEIGHT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.3)
    }

    fn keyword_weight() -> f64 {
        std::env::var("MEMPALACE_KEYWORD_WEIGHT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.3)
    }

    fn phrase_weight() -> f64 {
        std::env::var("MEMPALACE_PHRASE_WEIGHT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.6)
    }

    // ── check_duplicate ───────────────────────────────────────────────────────

    pub fn check_duplicate(
        &self,
        content: &str,
        threshold: f64,
        embedder: Option<&Embedder>,
    ) -> Result<DuplicateCheckResult> {
        if let Some(emb) = embedder {
            if let Some(vec_bytes) = emb.embed(content) {
                if let Some(resp) = self.check_duplicate_vector(&vec_bytes, threshold) {
                    return Ok(resp);
                }
            }
        }
        self.check_duplicate_exact(content)
    }

    fn check_duplicate_vector(
        &self,
        vec_bytes: &[u8],
        threshold: f64,
    ) -> Option<DuplicateCheckResult> {
        struct VecDupRow {
            id: String,
            wing: String,
            room: String,
            content: String,
            distance: f64,
        }
        let sql = "SELECT d.id, d.wing, d.room, d.content, v.distance
                   FROM vec_drawers v
                   JOIN drawers d ON v.rowid = d.rowid
                   WHERE v.embedding MATCH ?1 AND k = 5
                     AND (d.expires_at IS NULL OR d.expires_at > datetime('now'))
                   ORDER BY v.distance";
        let mut stmt = self.conn.prepare(sql).ok()?;
        let rows: Vec<VecDupRow> = stmt
            .query_map(params![vec_bytes], |row| {
                Ok(VecDupRow {
                    id: row.get(0)?,
                    wing: row.get(1)?,
                    room: row.get(2)?,
                    content: row.get(3)?,
                    distance: row.get(4)?,
                })
            })
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        let mut matches = Vec::new();
        let mut is_duplicate = false;
        for r in rows {
            let similarity = 1.0 - (r.distance * r.distance / 2.0);
            if similarity >= threshold {
                is_duplicate = true;
                let truncated: String = r.content.chars().take(200).collect();
                matches.push(DuplicateMatch {
                    id: r.id,
                    wing: r.wing,
                    room: r.room,
                    content: truncated,
                    similarity,
                });
            }
        }
        Some(DuplicateCheckResult {
            is_duplicate,
            matches,
        })
    }

    fn check_duplicate_exact(&self, content: &str) -> Result<DuplicateCheckResult> {
        struct ExactDupRow {
            id: String,
            wing: String,
            room: String,
            content: String,
        }
        let row: Option<ExactDupRow> = self
            .conn
            .query_row(
                "SELECT id, wing, room, content FROM drawers WHERE content = ?1 AND (expires_at IS NULL OR expires_at > datetime('now')) LIMIT 1",
                params![content],
                |row| {
                    Ok(ExactDupRow {
                        id: row.get(0)?,
                        wing: row.get(1)?,
                        room: row.get(2)?,
                        content: row.get(3)?,
                    })
                },
            )
            .optional()?;

        let (is_duplicate, matches) = if let Some(r) = row {
            let truncated: String = r.content.chars().take(200).collect();
            (
                true,
                vec![DuplicateMatch {
                    id: r.id,
                    wing: r.wing,
                    room: r.room,
                    content: truncated,
                    similarity: 1.0,
                }],
            )
        } else {
            (false, vec![])
        };

        Ok(DuplicateCheckResult {
            is_duplicate,
            matches,
        })
    }

    // ── upsert_drawer (for importers) ─────────────────────────────────────────

    /// Insert or replace a drawer with a caller-supplied stable ID.
    /// Used by importers (e.g. index-sessions) that want a stable key independent
    /// of content, so re-indexing updated content doesn't create duplicate drawers.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_drawer(
        &self,
        id: &str,
        wing: &str,
        room: &str,
        content: &str,
        source_file: Option<&str>,
        added_by: &str,
        filed_at: Option<&str>,
        embedder: Option<&Embedder>,
    ) -> Result<()> {
        // Get old rowid if exists (to clean up vec_drawers before replace)
        let old_rowid: Option<i64> = self
            .conn
            .query_row(
                "SELECT rowid FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;

        if let Some(old) = old_rowid {
            let _ = self
                .conn
                .execute("DELETE FROM vec_drawers WHERE rowid = ?1", params![old]);
            let _ = self
                .conn
                .execute("DELETE FROM vec_embedded WHERE rowid = ?1", params![old]);
        }

        let ft = filed_at.unwrap_or("datetime('now')");
        self.conn.execute(
            "INSERT OR REPLACE INTO drawers (id, wing, room, content, source_file, added_by, filed_at, authored_at, last_modified)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, CURRENT_TIMESTAMP)",
            params![id, wing, room, content, source_file, added_by, ft],
        )?;

        let rowid = self.conn.last_insert_rowid();
        if let Some(emb) = embedder {
            if let Some(vec_bytes) = emb.embed(content) {
                if self.add_embedding(rowid, &vec_bytes).is_ok() {
                    self.mark_embedded(rowid);
                }
            }
        }

        Ok(())
    }

    // ── add_drawer ────────────────────────────────────────────────────────────

    // Legacy public signature (6 args); kept until Phase 31 migrates callers.
    #[allow(clippy::too_many_arguments)]
    pub fn add_drawer(
        &self,
        wing: &str,
        room: &str,
        content: &str,
        source_file: Option<&str>,
        added_by: &str,
        embedder: Option<&Embedder>,
    ) -> Result<String> {
        self.add_drawer_ex(wing, room, content, source_file, added_by, embedder, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_drawer_ex(
        &self,
        wing: &str,
        room: &str,
        content: &str,
        source_file: Option<&str>,
        added_by: &str,
        embedder: Option<&Embedder>,
        expires_at: Option<&str>,
    ) -> Result<String> {
        // Generate deterministic ID: MD5(content + wing + room)
        let mut ctx = md5::Context::new();
        ctx.consume(content.as_bytes());
        ctx.consume(wing.as_bytes());
        ctx.consume(room.as_bytes());
        let hash = ctx.compute();
        let hex = format!("{hash:x}");
        let drawer_id = format!("drawer_{wing}_{room}_{}", &hex[..16]);

        let expires = expires_at.map(normalize_expires_at);

        with_busy_retry(|| {
            self.conn.execute(
            "INSERT OR IGNORE INTO drawers (id, wing, room, content, source_file, added_by, filed_at, authored_at, expires_at, last_modified)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, datetime('now'), datetime('now'), ?7, datetime('now'))",
            params![drawer_id, wing, room, content, source_file, added_by, expires],
        )
        })
        .map_err(|e| anyhow!("{e}"))?;

        let changes = self.conn.changes();
        if changes > 0 {
            let rowid = self.conn.last_insert_rowid();
            if let Some(emb) = embedder {
                if let Some(vec_bytes) = emb.embed(content) {
                    if self.add_embedding(rowid, &vec_bytes).is_ok() {
                        self.mark_embedded(rowid);
                    }
                }
            }
            let _ = crate::hallways::record_hallways(self, wing, room, content);
        }

        Ok(drawer_id)
    }

    pub fn set_authored_at(&self, drawer_id: &str, authored_at: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE drawers SET authored_at = ?1 WHERE id = ?2",
            params![authored_at, drawer_id],
        )?;
        Ok(())
    }

    // ── delete_drawer ─────────────────────────────────────────────────────────

    // ── update_drawer ─────────────────────────────────────────────────────────

    /// Update content (and optionally wing/room) of an existing drawer.
    /// Re-indexes FTS5 and re-embeds automatically.
    #[allow(clippy::too_many_arguments)] // Legacy public signature (6 args); kept until Phase 31
    pub fn update_drawer(
        &self,
        drawer_id: &str,
        new_content: &str,
        new_wing: Option<&str>,
        new_room: Option<&str>,
        embedder: Option<&Embedder>,
    ) -> Result<()> {
        // Get current values + rowid
        let (old_content, cur_wing, cur_room, rowid): (String, String, String, i64) = self
            .conn
            .query_row(
                "SELECT content, wing, room, rowid FROM drawers WHERE id = ?1",
                params![drawer_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(|_| PalaceError::DrawerNotFound(drawer_id.to_string()))?;

        let wing = new_wing.unwrap_or(&cur_wing);
        let room = new_room.unwrap_or(&cur_room);

        // Update the drawers table
        self.conn.execute(
            "UPDATE drawers SET content = ?1, wing = ?2, room = ?3, last_modified = CURRENT_TIMESTAMP WHERE id = ?4",
            params![new_content, wing, room, drawer_id],
        )?;

        // Sync FTS5 (triggers only fire on INSERT/DELETE, not UPDATE)
        // Delete old entry then insert new
        self.conn.execute(
            "INSERT INTO drawers_fts(drawers_fts, rowid, content, wing, room)
             VALUES ('delete', ?1, ?2, ?3, ?4)",
            params![rowid, old_content, cur_wing, cur_room],
        )?;
        self.conn.execute(
            "INSERT INTO drawers_fts(rowid, content, wing, room) VALUES (?1, ?2, ?3, ?4)",
            params![rowid, new_content, wing, room],
        )?;

        // Re-embed: remove old embedding, insert new
        let _ = self
            .conn
            .execute("DELETE FROM vec_drawers WHERE rowid = ?1", params![rowid]);
        let _ = self
            .conn
            .execute("DELETE FROM vec_embedded WHERE rowid = ?1", params![rowid]);

        if let Some(emb) = embedder {
            if let Some(vec_bytes) = emb.embed(new_content) {
                if self.add_embedding(rowid, &vec_bytes).is_ok() {
                    self.mark_embedded(rowid);
                }
            }
        }

        Ok(())
    }

    /// Bulk find-and-replace across all drawer content.
    /// Returns the number of drawers updated.
    /// Re-indexes FTS5 and clears stale embeddings.
    pub fn bulk_replace(
        &self,
        find: &str,
        replace: &str,
        wing: Option<&str>,
        embedder: Option<&Embedder>,
    ) -> Result<usize> {
        let rows = self.query_replace_rows(find, wing)?;
        if rows.is_empty() {
            return Ok(0);
        }
        for row in &rows {
            let new_content = row.content.replace(find, replace);
            self.apply_drawer_replacement(row, &new_content, embedder)?;
        }
        Ok(rows.len())
    }

    fn query_replace_rows(&self, find: &str, wing: Option<&str>) -> Result<Vec<ReplaceRow>> {
        let sql = match wing {
            Some(_) => {
                "SELECT id, rowid, content, wing, room FROM drawers \
                 WHERE content LIKE '%' || ?1 || '%' AND wing = ?2"
            }
            None => {
                "SELECT id, rowid, content, wing, room FROM drawers \
                 WHERE content LIKE '%' || ?1 || '%'"
            }
        };
        let mut stmt = self.conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| {
            Ok(ReplaceRow {
                id: r.get(0)?,
                rowid: r.get(1)?,
                content: r.get(2)?,
                wing: r.get(3)?,
                room: r.get(4)?,
            })
        };
        match wing {
            Some(w) => Ok(stmt
                .query_map(params![find, w], map_row)?
                .filter_map(Result::ok)
                .collect()),
            None => Ok(stmt
                .query_map(params![find], map_row)?
                .filter_map(Result::ok)
                .collect()),
        }
    }

    fn apply_drawer_replacement(
        &self,
        row: &ReplaceRow,
        new_content: &str,
        embedder: Option<&Embedder>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE drawers SET content = ?1, last_modified = CURRENT_TIMESTAMP WHERE id = ?2",
            params![new_content, row.id],
        )?;
        let _ = self.conn.execute(
            "INSERT INTO drawers_fts(drawers_fts, rowid, content, wing, room)
             VALUES ('delete', ?1, ?2, ?3, ?4)",
            params![row.rowid, row.content, row.wing, row.room],
        );
        let _ = self.conn.execute(
            "INSERT INTO drawers_fts(rowid, content, wing, room) VALUES (?1, ?2, ?3, ?4)",
            params![row.rowid, new_content, row.wing, row.room],
        );
        let _ = self.conn.execute(
            "DELETE FROM vec_drawers WHERE rowid = ?1",
            params![row.rowid],
        );
        let _ = self.conn.execute(
            "DELETE FROM vec_embedded WHERE rowid = ?1",
            params![row.rowid],
        );
        if let Some(emb) = embedder {
            if let Some(vec_bytes) = emb.embed(new_content) {
                if self.add_embedding(row.rowid, &vec_bytes).is_ok() {
                    self.mark_embedded(row.rowid);
                }
            }
        }
        Ok(())
    }

    pub fn delete_drawer(&self, drawer_id: &str) -> Result<()> {
        // Get rowid first
        let rowid: Option<i64> = self
            .conn
            .query_row(
                "SELECT rowid FROM drawers WHERE id = ?1",
                params![drawer_id],
                |r| r.get(0),
            )
            .optional()?;

        let rowid = rowid.ok_or_else(|| PalaceError::DrawerNotFound(drawer_id.to_string()))?;

        self.conn
            .execute("DELETE FROM drawers WHERE id = ?1", params![drawer_id])?;

        // Also delete embedding and shadow table entry
        let _ = self
            .conn
            .execute("DELETE FROM vec_drawers WHERE rowid = ?1", params![rowid]);
        let _ = self
            .conn
            .execute("DELETE FROM vec_embedded WHERE rowid = ?1", params![rowid]);

        Ok(())
    }

    /// Batch-file drawers with semantic dedup. Partial: one bad item does not abort others.
    pub fn checkpoint(
        &self,
        items: &[CheckpointItem],
        dedup_threshold: f64,
        added_by: &str,
        embedder: Option<&Embedder>,
    ) -> CheckpointResult {
        let mut added = Vec::new();
        let mut duplicates = Vec::new();
        let mut errors = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let wing = item.wing.as_str();
            let room = item.room.as_str();
            let content = item.content.as_str();
            if wing.is_empty() || room.is_empty() || content.is_empty() {
                errors.push(CheckpointError {
                    index: i,
                    error: "MissingRequiredArg: wing, room, and content are required".to_string(),
                });
                continue;
            }
            if let Err(e) = crate::validate::sanitize_name_required(wing, "wing")
                .and_then(|_| crate::validate::sanitize_name_required(room, "room"))
                .and_then(|_| crate::validate::sanitize_content(content))
            {
                errors.push(CheckpointError {
                    index: i,
                    error: e.to_string(),
                });
                continue;
            }
            match self.check_duplicate(content, dedup_threshold, embedder) {
                Ok(dup) if dup.is_duplicate => {
                    duplicates.push(CheckpointDuplicate {
                        index: i,
                        wing: wing.to_string(),
                        room: room.to_string(),
                        matched: dup.matches.into_iter().next(),
                    });
                }
                Ok(_) => match self.add_drawer(wing, room, content, None, added_by, embedder) {
                    Ok(id) => added.push(CheckpointAdded {
                        index: i,
                        id,
                        wing: wing.to_string(),
                        room: room.to_string(),
                    }),
                    Err(e) => errors.push(CheckpointError {
                        index: i,
                        error: e.to_string(),
                    }),
                },
                Err(e) => errors.push(CheckpointError {
                    index: i,
                    error: e.to_string(),
                }),
            }
        }
        CheckpointResult {
            added,
            duplicates,
            errors,
        }
    }

    pub fn delete_by_source(
        &self,
        source_file: &str,
        dry_run: bool,
    ) -> Result<DeleteBySourceResult> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM drawers WHERE source_file = ?1")?;
        let ids: Vec<String> = stmt
            .query_map(params![source_file], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        let match_count = ids.len();
        if dry_run {
            let sample: Vec<String> = ids.iter().take(5).cloned().collect();
            return Ok(DeleteBySourceResult {
                success: true,
                dry_run: true,
                match_count: Some(match_count),
                sample: Some(sample),
                hint: Some("Pass dry_run=false to delete these drawers."),
                deleted: None,
                ids: None,
            });
        }
        for id in &ids {
            self.delete_drawer(id)?;
        }
        Ok(DeleteBySourceResult {
            success: true,
            dry_run: false,
            match_count: None,
            sample: None,
            hint: None,
            deleted: Some(match_count),
            ids: Some(ids),
        })
    }

    pub fn purge_expired(&self, dry_run: bool) -> Result<PurgeExpiredResult> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM drawers WHERE expires_at IS NOT NULL AND expires_at <= datetime('now')",
        )?;
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        let match_count = ids.len();
        if dry_run {
            let sample: Vec<String> = ids.iter().take(5).cloned().collect();
            return Ok(PurgeExpiredResult {
                success: true,
                dry_run: true,
                match_count: Some(match_count),
                sample: Some(sample),
                hint: Some("Pass dry_run=false to permanently delete expired drawers."),
                purged: None,
                ids: None,
            });
        }
        for id in &ids {
            self.delete_drawer(id)?;
        }
        Ok(PurgeExpiredResult {
            success: true,
            dry_run: false,
            match_count: None,
            sample: None,
            hint: None,
            purged: Some(match_count),
            ids: Some(ids),
        })
    }

    pub fn sync_sources(
        &self,
        apply: bool,
        wing: Option<&str>,
        _project_dir: Option<&str>,
    ) -> Result<SyncSourcesResult> {
        let sql = match wing {
            Some(_) => {
                "SELECT id, source_file FROM drawers WHERE source_file IS NOT NULL AND wing = ?1"
            }
            None => "SELECT id, source_file FROM drawers WHERE source_file IS NOT NULL",
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows: Vec<(String, String)> = match wing {
            Some(w) => stmt
                .query_map(params![w], |r| Ok((r.get(0)?, r.get(1)?)))?
                .filter_map(Result::ok)
                .collect(),
            None => stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .filter_map(Result::ok)
                .collect(),
        };
        let mut kept = 0usize;
        let mut missing = Vec::new();
        let mut unresolved = Vec::new();
        for (id, source_file) in rows {
            let p = Path::new(&source_file);
            if p.exists() {
                kept += 1;
            } else if parent_dir_corroborated(p) {
                missing.push(SyncSourceItem { id, source_file });
            } else {
                unresolved.push(SyncSourceItem { id, source_file });
            }
        }
        let mut deleted = 0usize;
        if apply {
            for item in &missing {
                self.delete_drawer(&item.id)?;
                deleted += 1;
            }
        }
        let missing_count = missing.len();
        let missing_sample = missing.into_iter().take(5).collect();
        Ok(SyncSourcesResult {
            success: true,
            apply,
            kept,
            missing: missing_count,
            unresolved,
            gitignored: 0,
            deleted,
            missing_sample,
        })
    }

    // ── diary entries ─────────────────────────────────────────────────────────

    pub fn get_diary_entries(&self, wing: &str, limit: usize) -> Result<DiaryEntriesResult> {
        let mut stmt = self.conn.prepare(
            "SELECT content, filed_at FROM drawers
             WHERE wing = ?1 AND room = 'diary'
             ORDER BY filed_at DESC LIMIT ?2",
        )?;

        let lim_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows: Vec<(String, String)> = stmt
            .query_map(params![wing, lim_i64], |row| Ok((row.get(0)?, row.get(1)?)))
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        let mut entries = Vec::new();
        for (content, ts) in &rows {
            let date = if ts.len() >= 10 {
                &ts[..10]
            } else {
                ts.as_str()
            };
            // Parse [topic] prefix
            let (topic, body) = if let Some(stripped) = content.strip_prefix('[') {
                if let Some(close) = stripped.find("] ") {
                    let t = &stripped[..close];
                    let b = &stripped[close + 2..];
                    (t.to_string(), b.to_string())
                } else {
                    ("general".to_string(), content.clone())
                }
            } else {
                ("general".to_string(), content.clone())
            };

            entries.push(DiaryEntry {
                date: date.to_string(),
                timestamp: ts.clone(),
                topic,
                content: body,
            });
        }

        let entries_len = i64::try_from(entries.len()).unwrap_or(i64::MAX);
        let total: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM drawers WHERE wing = ?1 AND room = 'diary'",
                params![wing],
                |r| r.get(0),
            )
            .unwrap_or(entries_len);

        Ok(DiaryEntriesResult {
            entries,
            total,
            showing: entries_len,
        })
    }

    // ── graph tools ────────────────────────────────────────────────────────────

    fn load_room_wing_counts(&self, exclude_general: bool) -> Result<HashMap<String, RoomData>> {
        let sql = if exclude_general {
            "SELECT room, wing, COUNT(*) as cnt FROM drawers WHERE room != 'general' GROUP BY room, wing"
        } else {
            "SELECT room, wing, COUNT(*) as cnt FROM drawers GROUP BY room, wing"
        };
        let mut room_map: HashMap<String, RoomData> = HashMap::new();
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let room: String = row.get(0)?;
            let wing: String = row.get(1)?;
            let cnt: i64 = row.get(2)?;
            let entry = room_map.entry(room).or_default();
            entry.wings.push(wing);
            entry.count += cnt;
        }
        Ok(room_map)
    }

    pub fn traverse(&self, start_room: &str, max_hops: usize) -> Result<TraverseResult> {
        let room_map = self.load_room_wing_counts(false)?;
        if !room_map.contains_key(start_room) {
            let query_lower = start_room.to_lowercase();
            let suggestions: Vec<String> = room_map
                .keys()
                .filter(|k| k.to_lowercase().contains(&query_lower))
                .take(5)
                .cloned()
                .collect();
            return Ok(TraverseResult::NotFound {
                error: format!("Room '{start_room}' not found"),
                suggestions,
            });
        }

        let mut results = bfs_rooms(&room_map, start_room, max_hops);
        let rooms_visited = i64::try_from(results.len()).unwrap_or(i64::MAX);
        results.truncate(50);

        Ok(TraverseResult::Found {
            start_room: start_room.to_string(),
            connections: results,
            rooms_visited,
        })
    }

    fn load_room_recency_map(&self) -> Result<HashMap<String, TunnelRoomInfo>> {
        let mut room_map: HashMap<String, TunnelRoomInfo> = HashMap::new();
        let mut stmt = self.conn.prepare(
            "SELECT room, wing, COUNT(*) as cnt, MAX(filed_at) as recent
             FROM drawers GROUP BY room, wing",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let room: String = row.get(0)?;
            let wing: String = row.get(1)?;
            let cnt: i64 = row.get(2)?;
            let recent: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
            let entry = room_map.entry(room).or_default();
            entry.wings.insert(wing);
            entry.count += cnt;
            if recent > entry.recent {
                entry.recent = recent;
            }
        }
        Ok(room_map)
    }

    pub fn find_tunnels(
        &self,
        wing_a: Option<&str>,
        wing_b: Option<&str>,
    ) -> Result<FindTunnelsResult> {
        let room_map = self.load_room_recency_map()?;
        let mut tunnels: Vec<TunnelMatch> = room_map
            .into_iter()
            .filter(|(_, ri)| {
                ri.wings.len() >= 2
                    && wing_a.is_none_or(|wa| ri.wings.contains(wa))
                    && wing_b.is_none_or(|wb| ri.wings.contains(wb))
            })
            .map(|(room, ri)| {
                let mut wings_sorted: Vec<String> = ri.wings.into_iter().collect();
                wings_sorted.sort();
                TunnelMatch {
                    room,
                    wings: wings_sorted,
                    count: ri.count,
                    recent: ri.recent,
                }
            })
            .collect();

        tunnels.sort_by_key(|t| std::cmp::Reverse(t.count));
        tunnels.truncate(50);

        Ok(FindTunnelsResult {
            tunnels,
            wing_a: wing_a.map(str::to_string),
            wing_b: wing_b.map(str::to_string),
        })
    }

    pub fn graph_stats(&self) -> Result<GraphStats> {
        use std::collections::HashSet;

        let room_map = self.load_room_wing_counts(true)?;
        let total_rooms = i64::try_from(room_map.len()).unwrap_or(i64::MAX);
        let total_drawers = self.get_drawer_count();

        let mut all_wings: HashSet<String> = HashSet::new();
        let mut rooms_per_wing: BTreeMap<String, i64> = BTreeMap::new();
        let mut tunnel_rooms: i64 = 0;
        let mut total_edges: i64 = 0;
        let mut top_tunnels: Vec<TopTunnel> = Vec::new();

        for (room, rd) in &room_map {
            let unique_wings: HashSet<&String> = rd.wings.iter().collect();
            for &w in &unique_wings {
                all_wings.insert(w.clone());
                *rooms_per_wing.entry(w.clone()).or_default() += 1;
            }
            let n = i64::try_from(unique_wings.len()).unwrap_or(i64::MAX);
            if n >= 2 {
                tunnel_rooms += 1;
                total_edges += n * (n - 1) / 2;
                let mut ws: Vec<String> = unique_wings.into_iter().cloned().collect();
                ws.sort();
                top_tunnels.push(TopTunnel {
                    room: room.clone(),
                    wings: ws,
                    count: rd.count,
                });
            }
        }

        top_tunnels.sort_by_key(|t| std::cmp::Reverse(t.wings.len()));
        top_tunnels.truncate(10);

        Ok(GraphStats {
            total_rooms,
            total_wings: i64::try_from(all_wings.len()).unwrap_or(i64::MAX),
            total_drawers,
            tunnel_rooms,
            total_edges,
            rooms_per_wing,
            top_tunnels,
        })
    }

    /// List recently filed drawers, ordered by `filed_at` descending.
    pub fn list_recent(
        &self,
        limit: usize,
        wing: Option<&str>,
        since: Option<&str>,
    ) -> Result<Vec<RecentDrawer>> {
        let (filter_sql, filter_params) = Self::build_filter_clause(wing, None, 1);
        let since_clause = if since.is_some() {
            let idx = filter_params.len() + 1;
            format!(" AND d.filed_at >= ?{idx}")
        } else {
            String::new()
        };
        let exp_sql = Self::expires_clause(false);

        let sql = format!(
            "SELECT d.id, d.wing, d.room, d.content, d.filed_at
             FROM drawers d
             WHERE 1=1{filter_sql}{since_clause}{exp_sql}
             ORDER BY d.filed_at DESC LIMIT {limit}"
        );

        let mut stmt = self.conn.prepare(&sql)?;

        let mut all_params = filter_params;
        if let Some(s) = since {
            all_params.push(SqlValue::Text(s.to_string()));
        }

        let results: Vec<RecentDrawer> = stmt
            .query_map(rusqlite::params_from_iter(all_params.iter()), |row| {
                Ok(RecentDrawer {
                    id: row.get(0)?,
                    wing: row.get(1)?,
                    room: row.get(2)?,
                    content: row.get(3)?,
                    filed_at: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                })
            })
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        Ok(results)
    }

    // ── export / backup / restore ──────────────────────────────────────────────

    /// Export drawers as JSON Lines string. Filter by wing and/or room.
    pub fn export_drawers(&self, wing: Option<&str>, room: Option<&str>) -> Result<String> {
        #[derive(Serialize)]
        struct ExportedDrawerRow {
            id: String,
            wing: String,
            room: String,
            content: String,
            source_file: Option<String>,
            filed_at: Option<String>,
        }

        let (sql, params): (&str, Vec<SqlValue>) = match (wing, room) {
            (Some(w), Some(r)) => (
                "SELECT id, wing, room, content, source_file, filed_at
                 FROM drawers WHERE wing = ?1 AND room = ?2 ORDER BY filed_at DESC",
                vec![SqlValue::Text(w.to_string()), SqlValue::Text(r.to_string())],
            ),
            (Some(w), None) => (
                "SELECT id, wing, room, content, source_file, filed_at
                 FROM drawers WHERE wing = ?1 ORDER BY filed_at DESC",
                vec![SqlValue::Text(w.to_string())],
            ),
            (None, Some(r)) => (
                "SELECT id, wing, room, content, source_file, filed_at
                 FROM drawers WHERE room = ?1 ORDER BY filed_at DESC",
                vec![SqlValue::Text(r.to_string())],
            ),
            (None, None) => (
                "SELECT id, wing, room, content, source_file, filed_at
                 FROM drawers ORDER BY filed_at DESC",
                vec![],
            ),
        };

        let mut stmt = self.conn.prepare(sql)?;
        let items: Vec<ExportedDrawerRow> = stmt
            .query_map(rusqlite::params_from_iter(params.iter()), |r| {
                Ok(ExportedDrawerRow {
                    id: r.get(0)?,
                    wing: r.get(1)?,
                    room: r.get(2)?,
                    content: r.get(3)?,
                    source_file: r.get(4)?,
                    filed_at: r.get(5)?,
                })
            })
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        let lines: Vec<String> = items
            .iter()
            .filter_map(|v| serde_json::to_string(v).ok())
            .collect();
        Ok(lines.join("\n"))
    }

    /// Export all knowledge graph triples as JSON.
    pub fn export_kg(&self) -> Result<ExportKgResult> {
        let mut stmt = self.conn.prepare(
            "SELECT subject, predicate, object, valid_from, valid_until, source_closet
             FROM triples ORDER BY subject",
        )?;
        let triples: Vec<ExportedTriple> = stmt
            .query_map([], |r| {
                Ok(ExportedTriple {
                    subject: r.get(0)?,
                    predicate: r.get(1)?,
                    object: r.get(2)?,
                    valid_from: r.get(3)?,
                    valid_until: r.get(4)?,
                    source_closet: r.get(5)?,
                })
            })
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        let count = triples.len();
        Ok(ExportKgResult { triples, count })
    }

    /// Backup the palace database by copying the file.
    pub fn backup(&self, path: Option<&str>) -> Result<String> {
        let source = self.conn.path().unwrap_or("unknown").to_string();
        let dest = if let Some(p) = path {
            p.to_string()
        } else {
            let dir = std::path::Path::new(&source)
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join("backups");
            std::fs::create_dir_all(&dir)?;
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            dir.join(format!("palace-backup-{ts}.db"))
                .to_str()
                .unwrap_or("backup.db")
                .to_string()
        };
        std::fs::copy(&source, &dest)?;
        Ok(dest)
    }

    /// Restore from a backup file. Warning: overwrites current data.
    pub fn restore(&self, backup_path: &str) -> Result<()> {
        let source = self.conn.path().unwrap_or("unknown").to_string();
        if !std::path::Path::new(backup_path).exists() {
            return Err(anyhow!("Backup file not found: {backup_path}"));
        }
        std::fs::copy(backup_path, &source)?;
        Ok(())
    }

    // ── integrity check ────────────────────────────────────────────────────────

    /// Run integrity checks across all indices. Returns a report of any issues found.
    #[allow(clippy::unnecessary_wraps)] // Public API returns Result for forward compatibility
    pub fn integrity_check(&self) -> Result<IntegrityReport> {
        let mut issues = Vec::new();

        // Check FTS ↔ drawers parity
        let drawer_count = self.get_drawer_count();
        let fts_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM drawers_fts", [], |r| r.get(0))
            .unwrap_or(0);
        if drawer_count != fts_count {
            issues.push(format!(
                "FTS index drift: {drawer_count} drawers, {fts_count} FTS rows"
            ));
        }

        // Check vec_embedded ↔ vec_drawers_rowids parity
        let _sync = self.conn.execute_batch(
            "INSERT OR IGNORE INTO vec_embedded(rowid) SELECT rowid FROM vec_drawers_rowids;",
        );
        let embedded_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM vec_embedded", [], |r| r.get(0))
            .unwrap_or(0);
        if drawer_count != embedded_count {
            issues.push(format!(
                "Embedding gap: {drawer_count} drawers, {embedded_count} embedded"
            ));
        }

        let triple_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM triples", [], |r| r.get(0))
            .unwrap_or(0);
        let tunnel_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM tunnels", [], |r| r.get(0))
            .unwrap_or(0);

        Ok(IntegrityReport {
            healthy: issues.is_empty(),
            counts: IntegrityCounts {
                drawers: drawer_count,
                fts_rows: fts_count,
                embedded: embedded_count,
                triples: triple_count,
                tunnels: tunnel_count,
            },
            issues,
        })
    }

    // ── tunnel CRUD ────────────────────────────────────────────────────────────

    /// Create an explicit cross-wing tunnel. Idempotent: returns existing ID
    /// if a tunnel between the same (source, target) already exists.
    #[allow(clippy::too_many_arguments)] // Legacy public signature (6 args); kept until Phase 31
    pub fn create_tunnel(
        &self,
        source_wing: &str,
        source_room: &str,
        target_wing: &str,
        target_room: &str,
        label: &str,
    ) -> Result<String> {
        self.create_tunnel_ex(
            source_wing,
            source_room,
            target_wing,
            target_room,
            label,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_tunnel_ex(
        &self,
        source_wing: &str,
        source_room: &str,
        target_wing: &str,
        target_room: &str,
        label: &str,
        source_drawer_id: Option<&str>,
        target_drawer_id: Option<&str>,
    ) -> Result<String> {
        // Check existing
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM tunnels WHERE source_wing=?1 AND source_room=?2 AND target_wing=?3 AND target_room=?4",
                params![source_wing, source_room, target_wing, target_room],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok(id);
        }

        let hash = md5::compute(
            format!("{source_wing}{source_room}{target_wing}{target_room}").as_bytes(),
        );
        let id = format!("tunnel_{hash:x}");
        self.conn.execute(
            "INSERT INTO tunnels (id, source_wing, source_room, target_wing, target_room, label, source_drawer_id, target_drawer_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                source_wing,
                source_room,
                target_wing,
                target_room,
                label,
                source_drawer_id,
                target_drawer_id
            ],
        )?;
        Ok(id)
    }

    /// List explicit tunnels, optionally filtered by wing.
    pub fn list_tunnels(&self, wing: Option<&str>) -> Result<ListTunnelsResult> {
        let sql = match wing {
            Some(_) => "SELECT id, source_wing, source_room, target_wing, target_room, label, created_at FROM tunnels WHERE source_wing=?1 OR target_wing=?1 ORDER BY created_at DESC",
            None => "SELECT id, source_wing, source_room, target_wing, target_room, label, created_at FROM tunnels ORDER BY created_at DESC",
        };
        let mut stmt = self.conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| {
            Ok(ExplicitTunnel {
                id: r.get(0)?,
                source_wing: r.get(1)?,
                source_room: r.get(2)?,
                target_wing: r.get(3)?,
                target_room: r.get(4)?,
                label: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                created_at: r.get(6)?,
            })
        };
        let tunnels: Vec<ExplicitTunnel> = match wing {
            Some(w) => stmt
                .query_map(params![w], map_row)
                .map(|iter| iter.filter_map(Result::ok).collect())
                .unwrap_or_default(),
            None => stmt
                .query_map([], map_row)
                .map(|iter| iter.filter_map(Result::ok).collect())
                .unwrap_or_default(),
        };
        let count = tunnels.len();
        Ok(ListTunnelsResult { tunnels, count })
    }

    /// Delete an explicit tunnel by ID.
    pub fn delete_tunnel(&self, id: &str) -> Result<()> {
        let changes = self
            .conn
            .execute("DELETE FROM tunnels WHERE id=?1", params![id])?;
        if changes == 0 {
            return Err(anyhow!("TunnelNotFound"));
        }
        Ok(())
    }

    /// Follow tunnels from a wing/room to see connected drawers in other wings.
    pub fn follow_tunnels(&self, wing: &str, room: &str) -> Result<FollowTunnelsResult> {
        let mut stmt = self.conn.prepare(
            "SELECT source_wing, source_room, target_wing, target_room, label FROM tunnels
             WHERE (source_wing=?1 AND source_room=?2) OR (target_wing=?1 AND target_room=?2)",
        )?;
        let tunnels: Vec<FollowedTunnel> = stmt
            .query_map(params![wing, room], |r| {
                Ok(FollowedTunnel {
                    source_wing: r.get(0)?,
                    source_room: r.get(1)?,
                    target_wing: r.get(2)?,
                    target_room: r.get(3)?,
                    label: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                })
            })
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        let count = tunnels.len();
        Ok(FollowTunnelsResult {
            wing: wing.to_string(),
            room: room.to_string(),
            tunnels,
            count,
        })
    }

    // ── drawer CRUD completeness ───────────────────────────────────────────────

    /// Fetch a single drawer by ID with full content.
    pub fn get_drawer(&self, drawer_id: &str) -> Result<DrawerDetail> {
        let row: Option<DrawerDetail> = self
            .conn
            .query_row(
                "SELECT wing, room, content, source_file, filed_at FROM drawers WHERE id=?1",
                params![drawer_id],
                |r| {
                    Ok(DrawerDetail {
                        id: drawer_id.to_string(),
                        wing: r.get(0)?,
                        room: r.get(1)?,
                        content: r.get(2)?,
                        source_file: r.get(3)?,
                        filed_at: r.get(4)?,
                    })
                },
            )
            .optional()?;

        row.ok_or_else(|| PalaceError::DrawerNotFound(drawer_id.to_string()).into())
    }

    /// Paginated drawer listing with wing/room filters.
    #[allow(dead_code)]
    pub fn list_drawers(
        &self,
        wing: Option<&str>,
        room: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<ListDrawersResult> {
        self.list_drawers_range(wing, room, limit, offset, None, None, false)
    }

    // Legacy shim with 7 params; will be replaced by typed request struct in Phase 31.
    #[allow(clippy::too_many_arguments)]
    pub fn list_drawers_range(
        &self,
        wing: Option<&str>,
        room: Option<&str>,
        limit: usize,
        offset: usize,
        since: Option<&str>,
        before: Option<&str>,
        include_expired: bool,
    ) -> Result<ListDrawersResult> {
        let (filter_sql, filter_params) = Self::build_filter_clause(wing, room, 1);
        let (date_sql, date_params) =
            Self::build_date_clause(since, before, 1 + filter_params.len());
        let exp_sql = Self::expires_clause(include_expired);
        let count_sql =
            format!("SELECT COUNT(*) FROM drawers d WHERE 1=1{filter_sql}{date_sql}{exp_sql}");
        let mut count_params = filter_params.clone();
        count_params.extend(date_params.clone());
        let total: i64 = self
            .conn
            .prepare(&count_sql)
            .ok()
            .and_then(|mut s| {
                s.query_row(rusqlite::params_from_iter(count_params.iter()), |r| {
                    r.get(0)
                })
                .ok()
            })
            .unwrap_or(0);

        let sql = format!(
            "SELECT id, wing, room, content, source_file, filed_at, authored_at,
                    (expires_at IS NOT NULL AND expires_at <= datetime('now'))
             FROM drawers d WHERE 1=1{filter_sql}{date_sql}{exp_sql}
             ORDER BY COALESCE(authored_at, filed_at) DESC LIMIT {limit} OFFSET {offset}"
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|_| anyhow!("query error"))?;
        let mut all_params = filter_params;
        all_params.extend(date_params);
        let drawers: Vec<DrawerSummary> = stmt
            .query_map(rusqlite::params_from_iter(all_params.iter()), |r| {
                let doc: String = r.get(3)?;
                let content_preview: String = doc.chars().take(200).collect();
                let is_expired: bool = r.get(7)?;
                Ok(DrawerSummary {
                    id: r.get(0)?,
                    wing: r.get(1)?,
                    room: r.get(2)?,
                    content_preview,
                    source_file: r.get(4)?,
                    filed_at: r.get(5)?,
                    authored_at: r.get(6)?,
                    expired: (include_expired && is_expired).then_some(true),
                })
            })
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        Ok(ListDrawersResult {
            drawers,
            total,
            limit,
            offset,
        })
    }
}

struct ReplaceRow {
    id: String,
    rowid: i64,
    content: String,
    wing: String,
    room: String,
}

#[derive(Default)]
struct TunnelRoomInfo {
    wings: std::collections::HashSet<String>,
    count: i64,
    recent: String,
}

#[derive(Default)]
struct RoomData {
    wings: Vec<String>,
    count: i64,
}

fn bfs_rooms(
    room_map: &HashMap<String, RoomData>,
    start_room: &str,
    max_hops: usize,
) -> Vec<TraverseEntry> {
    use std::collections::HashSet;

    let start_data = &room_map[start_room];
    let mut results = vec![TraverseEntry {
        room: start_room.to_string(),
        wings: start_data.wings.clone(),
        count: start_data.count,
        hop: 0,
    }];
    let mut visited: HashSet<String> = HashSet::from([start_room.to_string()]);
    let mut frontier: Vec<(String, usize)> = vec![(start_room.to_string(), 0)];
    let mut fi = 0;

    while fi < frontier.len() {
        let (current_room, depth) = frontier[fi].clone();
        fi += 1;
        if depth >= max_hops {
            continue;
        }
        let current_wings: HashSet<&str> = room_map[current_room.as_str()]
            .wings
            .iter()
            .map(String::as_str)
            .collect();
        for (candidate, data) in room_map {
            if visited.contains(candidate)
                || !data
                    .wings
                    .iter()
                    .any(|w| current_wings.contains(w.as_str()))
            {
                continue;
            }
            visited.insert(candidate.clone());
            results.push(TraverseEntry {
                room: candidate.clone(),
                wings: data.wings.clone(),
                count: data.count,
                hop: depth + 1,
            });
            if depth + 1 < max_hops {
                frontier.push((candidate.clone(), depth + 1));
            }
        }
    }
    results.sort_by(|a, b| a.hop.cmp(&b.hop).then_with(|| b.count.cmp(&a.count)));
    results
}

fn retain_by_max_distance(hits: &mut Vec<RawHit>, max_distance: Option<f64>) {
    if let Some(max_d) = max_distance {
        hits.retain(|h| h.score <= max_d);
    }
}

fn parent_dir_corroborated(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if !parent.is_dir() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    entries
        .flatten()
        .any(|e| e.metadata().is_ok_and(|m| m.is_file()))
}

struct HybridMeta {
    hit: RawHit,
    distance: Option<f64>,
}

type RrfFusionResult = (HashMap<String, f64>, HashMap<String, HybridMeta>);

fn fuse_rrf_hits(vec_hits: Vec<RawHit>, fts_hits: Vec<RawHit>) -> RrfFusionResult {
    const K: f64 = 60.0;
    let mut scores: HashMap<String, f64> = HashMap::new();
    let mut meta: HashMap<String, HybridMeta> = HashMap::new();

    for (i, hit) in vec_hits.into_iter().enumerate() {
        *scores.entry(hit.id.clone()).or_insert(0.0) += 1.0 / (K + usize_to_f64(i) + 1.0);
        let dist = hit.score;
        meta.entry(hit.id.clone()).or_insert(HybridMeta {
            hit,
            distance: Some(dist),
        });
    }
    for (i, hit) in fts_hits.into_iter().enumerate() {
        *scores.entry(hit.id.clone()).or_insert(0.0) += 1.0 / (K + usize_to_f64(i) + 1.0);
        meta.entry(hit.id.clone()).or_insert(HybridMeta {
            hit,
            distance: None,
        });
    }
    (scores, meta)
}

fn apply_recency_boost(scores: &mut HashMap<String, f64>, meta: &HashMap<String, HybridMeta>) {
    let now = Database::now_epoch_secs();
    let half_life = Database::recency_half_life();
    let weight = Database::recency_weight();

    for (id, score) in scores {
        if let Some(m) = meta.get(id) {
            if let Some(age_secs) = parse_filed_at_age(&m.hit.filed_at, now) {
                let boost = 1.0 / (1.0 + age_secs / half_life);
                *score *= 1.0 + weight * boost;
            }
        }
    }
}

fn apply_keyword_and_phrase_boost(
    query: &str,
    scores: &mut HashMap<String, f64>,
    meta: &HashMap<String, HybridMeta>,
) {
    let kw_weight = Database::keyword_weight();
    let phrase_weight = Database::phrase_weight();
    let phrases = extract_quoted_phrases(query);

    for (id, score) in scores {
        if let Some(m) = meta.get(id) {
            let overlap = keyword_overlap(query, &m.hit.content);
            if overlap.is_finite() {
                *score *= 1.0 + kw_weight * overlap;
            }
            if !phrases.is_empty() {
                let lower = m.hit.content.to_lowercase();
                if phrases.iter().any(|p| lower.contains(&p.to_lowercase())) {
                    *score *= 1.0 + phrase_weight;
                }
            }
        }
    }
}

fn rank_and_paginate_hits(
    scores: HashMap<String, f64>,
    meta: &HashMap<String, HybridMeta>,
    offset: usize,
    limit: usize,
    include_expired: bool,
) -> SearchResponse {
    let mut ranked: Vec<(String, f64)> = scores.into_iter().collect();
    ranked.sort_by(
        |a, b| match b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal) {
            std::cmp::Ordering::Equal => {
                let fa = meta.get(&a.0).map_or("", |m| m.hit.filed_at.as_str());
                let fb = meta.get(&b.0).map_or("", |m| m.hit.filed_at.as_str());
                fb.cmp(fa).then_with(|| a.0.cmp(&b.0))
            }
            ord @ (std::cmp::Ordering::Less | std::cmp::Ordering::Greater) => ord,
        },
    );

    let total = ranked.len();
    let results: Vec<SearchHit> = ranked
        .into_iter()
        .skip(offset)
        .take(limit)
        .filter_map(|(id, score)| {
            let m = meta.get(&id)?;
            Some(SearchHit {
                id,
                wing: m.hit.wing.clone(),
                room: m.hit.room.clone(),
                content: m.hit.content.clone(),
                filed_at: m.hit.filed_at.clone(),
                source_file: m.hit.source_file.clone(),
                rank: score,
                distance: m.distance,
                similarity: m.distance.map(|d| 1.0 - d / 2.0),
                expired: (include_expired && m.hit.expired).then_some(true),
                possibly_superseded_by: None,
            })
        })
        .collect();

    SearchResponse {
        results,
        total,
        limit,
        offset,
    }
}

fn with_busy_retry<T, F>(mut op: F) -> rusqlite::Result<T>
where
    F: FnMut() -> rusqlite::Result<T>,
{
    let mut delay = 10u64;
    for attempt in 0..5 {
        match op() {
            Ok(v) => return Ok(v),
            Err(rusqlite::Error::SqliteFailure(e, msg))
                if matches!(
                    e.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                if attempt == 4 {
                    return Err(rusqlite::Error::SqliteFailure(e, msg));
                }
                std::thread::sleep(std::time::Duration::from_millis(delay));
                delay = (delay * 2).min(160);
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

fn normalize_expires_at(s: &str) -> String {
    s.replace('T', " ").trim_end_matches('Z').trim().to_string()
}

/// Parse a `filed_at` string (format "YYYY-MM-DD HH:MM:SS" or ISO) into seconds
/// since epoch, then return the age relative to `now_secs`. Returns `None` on parse failure.
fn parse_filed_at_age(filed_at: &str, now_secs: f64) -> Option<f64> {
    filed_at_epoch(filed_at).map(|epoch_secs| (now_secs - epoch_secs).max(0.0))
}

fn filed_at_epoch(filed_at: &str) -> Option<f64> {
    if filed_at.is_empty() {
        return None;
    }
    let ts = filed_at.trim().replace('T', " ");
    let ts = ts.trim_end_matches('Z');
    let parts: Vec<&str> = ts.split(&[' ', '-', ':'][..]).collect();
    if parts.len() < 3 {
        return None;
    }
    let year: i32 = parts[0].parse().ok()?;
    let month: u32 = parts[1].parse().ok()?;
    let day: u32 = parts[2].parse().ok()?;
    let hour: u32 = parts.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
    let min: u32 = parts.get(4).and_then(|s| s.parse().ok()).unwrap_or(0);
    let sec: u32 = parts.get(5).and_then(|s| s.parse().ok()).unwrap_or(0);
    let days = f64::from(year - 1970) * 365.25
        + f64::from(month.saturating_sub(1)) * 30.44
        + f64::from(day);
    Some(days * 86400.0 + f64::from(hour) * 3600.0 + f64::from(min) * 60.0 + f64::from(sec))
}

fn token_jaccard(a: &str, b: &str) -> f64 {
    let tok = |s: &str| {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.len() > 1)
            .map(ToString::to_string)
            .collect::<std::collections::HashSet<_>>()
    };
    let sa = tok(a);
    let sb = tok(b);
    if sa.is_empty() && sb.is_empty() {
        return 1.0;
    }
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = usize_to_f64(sa.intersection(&sb).count());
    let union = usize_to_f64(sa.union(&sb).count());
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn annotate_contradictions(results: &mut [SearchHit]) {
    const THRESHOLD: f64 = 0.9;
    const DAY: f64 = 86400.0;
    let n = results.len().min(10);
    if n < 2 {
        return;
    }
    for i in 0..n {
        for j in (i + 1)..n {
            if token_jaccard(&results[i].content, &results[j].content) < THRESHOLD {
                continue;
            }
            let (Some(ei), Some(ej)) = (
                filed_at_epoch(&results[i].filed_at),
                filed_at_epoch(&results[j].filed_at),
            ) else {
                continue;
            };
            if (ei - ej).abs() <= DAY {
                continue;
            }
            let (older, newer) = if ei < ej { (i, j) } else { (j, i) };
            let newer_id = results[newer].id.clone();
            if !newer_id.is_empty() {
                results[older].possibly_superseded_by = Some(newer_id);
            }
        }
    }
}

// ── FTS5 query sanitization ───────────────────────────────────────────────────

const SEARCH_STOPWORDS: &[&str] = &[
    "the", "a", "an", "to", "of", "in", "for", "on", "and", "or", "is", "was", "it", "at", "by",
    "be", "as", "with", "from", "that", "this", "are", "were", "been", "but", "not", "no", "so",
    "if", "then", "than", "what", "when", "where", "who", "how", "why", "did", "do", "does", "can",
    "could", "would", "should", "i", "you", "we", "they", "he", "she", "my", "your",
];

fn tokenize_query(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .filter(|t| !SEARCH_STOPWORDS.contains(&t.as_str()))
        .collect()
}

fn keyword_overlap(query: &str, content: &str) -> f64 {
    let q_tokens = tokenize_query(query);
    if q_tokens.is_empty() {
        return 0.0;
    }
    let content_l = content.to_lowercase();
    let hits = q_tokens
        .iter()
        .filter(|t| {
            content_l
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w == t.as_str())
        })
        .count();
    usize_to_f64(hits) / usize_to_f64(q_tokens.len())
}

fn extract_quoted_phrases(query: &str) -> Vec<String> {
    let mut phrases = Vec::new();
    for (open, close) in [('\'', '\''), ('"', '"')] {
        let mut rest = query;
        while let Some(start) = rest.find(open) {
            let after = &rest[start + 1..];
            if let Some(end) = after.find(close) {
                let phrase = after[..end].trim();
                if !phrase.is_empty() {
                    phrases.push(phrase.to_string());
                }
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
    }
    phrases
}

fn sanitize_fts_query(query: &str) -> String {
    let phrases = extract_quoted_phrases(query);

    // Explicit FTS5 operators (other than quotes) pass through.
    if query.contains('*')
        || query.contains('(')
        || query.contains(')')
        || query.contains('+')
        || query.contains(" AND ")
        || query.contains(" OR ")
        || query.contains(" NOT ")
    {
        let mut q = query.to_string();
        for p in &phrases {
            q = q.replace(&format!("'{p}'"), &format!("\"{p}\""));
        }
        return q;
    }

    let mut stripped = query.to_string();
    for p in &phrases {
        stripped = stripped.replace(&format!("'{p}'"), " ");
        stripped = stripped.replace(&format!("\"{p}\""), " ");
    }
    let mut parts: Vec<String> = phrases.iter().map(|p| format!("\"{p}\"")).collect();
    let tokens: Vec<&str> = stripped.split_whitespace().collect();
    if tokens.len() <= 1 && parts.is_empty() {
        // Single bareword passes through — unless it contains punctuation
        // that FTS5 would misparse (e.g. `read-only` → column `-only`).
        if let Some(tok) = tokens.first() {
            return quote_unsafe_fts_token(tok);
        }
        return query.to_string();
    }
    parts.extend(tokens.into_iter().map(quote_unsafe_fts_token));
    if parts.is_empty() {
        query.to_string()
    } else {
        parts.join(" OR ")
    }
}

/// Quote an FTS5 token when it contains characters that are unsafe in a
/// bareword (`-`, `.`, `:` …). A hyphenated bareword parses as subtraction
/// and silently zeroes out results; quoting makes it a phrase, which the
/// default tokenizer splits back into its component tokens.
fn quote_unsafe_fts_token(tok: &str) -> String {
    let safe = tok
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '*');
    if safe {
        tok.to_string()
    } else {
        format!("\"{tok}\"")
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    // Helper: create a fresh test palace in a temp directory
    fn test_db() -> (TempDir, Database) {
        let dir = TempDir::new().unwrap();
        let db = Database::open(dir.path().to_str().unwrap()).unwrap();
        (dir, db)
    }

    // ── Database open & schema ──────────────────────────────────────────────────

    #[test]
    fn test_open_creates_tables() {
        let (_dir, db) = test_db();
        // drawers, drawers_fts, triples must always exist.
        // vec_drawers only exists if sqlite-vec extension is loaded.
        let required: &[&str] = &["drawers", "drawers_fts", "triples", "vec_embedded"];
        for name in required {
            let exists: bool = db.conn.query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type IN ('table','view') AND name = ?1",
                params![name],
                |r| r.get(0),
            ).unwrap();
            assert!(exists, "expected table {name} to exist");
        }
    }

    #[test]
    fn test_tables_have_expected_columns() {
        let (_dir, db) = test_db();
        let cols: Vec<String> = db
            .conn
            .prepare("PRAGMA table_info(drawers)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert!(cols.contains(&"id".to_string()));
        assert!(cols.contains(&"wing".to_string()));
        assert!(cols.contains(&"room".to_string()));
        assert!(cols.contains(&"content".to_string()));
        assert!(cols.contains(&"source_file".to_string()));
        assert!(cols.contains(&"added_by".to_string()));
        assert!(cols.contains(&"filed_at".to_string()));
    }

    // ── add_drawer ──────────────────────────────────────────────────────────────

    #[test]
    fn test_add_drawer_basic() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("proj", "notes", "hello world", None, "test", None)
            .unwrap();
        assert!(id.starts_with("drawer_"));
        // Verify in drawers table
        let content: String = db
            .conn
            .query_row(
                "SELECT content FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(content, "hello world");
    }

    #[test]
    fn test_add_drawer_sets_wing_and_room() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("mywing", "myroom", "content", None, "test", None)
            .unwrap();
        let (wing, room): (String, String) = db
            .conn
            .query_row(
                "SELECT wing, room FROM drawers WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(wing, "mywing");
        assert_eq!(room, "myroom");
    }

    #[test]
    fn test_add_drawer_idempotent_same_content() {
        let (_dir, db) = test_db();
        let id1 = db
            .add_drawer("w", "r", "same content", None, "test", None)
            .unwrap();
        let id2 = db
            .add_drawer("w", "r", "same content", None, "test", None)
            .unwrap();
        assert_eq!(id1, id2);
        let count = db.get_drawer_count();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_add_drawer_different_content_different_id() {
        let (_dir, db) = test_db();
        let id1 = db
            .add_drawer("w", "r", "content A", None, "test", None)
            .unwrap();
        let id2 = db
            .add_drawer("w", "r", "content B", None, "test", None)
            .unwrap();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_add_drawer_different_wing_different_id() {
        let (_dir, db) = test_db();
        let id1 = db
            .add_drawer("wing1", "room", "content", None, "test", None)
            .unwrap();
        let id2 = db
            .add_drawer("wing2", "room", "content", None, "test", None)
            .unwrap();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_add_drawer_with_source_file() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "content", Some("/path/to/file.rs"), "test", None)
            .unwrap();
        let sf: String = db
            .conn
            .query_row(
                "SELECT source_file FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sf, "/path/to/file.rs");
    }

    #[test]
    fn test_add_drawer_filed_at_is_set() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "content", None, "test", None)
            .unwrap();
        let filed_at: String = db
            .conn
            .query_row(
                "SELECT filed_at FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!filed_at.is_empty());
        // Should be a datetime string (YYYY-MM-DD HH:MM:SS)
        assert!(filed_at.contains('-'));
    }

    #[test]
    fn test_add_drawer_fts_indexed() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "hello unique zigzag", None, "test", None)
            .unwrap();
        // Look up the rowid
        let rowid: i64 = db
            .conn
            .query_row(
                "SELECT rowid FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        // Verify FTS index has this rowid
        let fts_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM drawers_fts WHERE rowid = ?1",
                params![rowid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_count, 1);
    }

    // ── get_drawer_count ────────────────────────────────────────────────────────

    #[test]
    fn test_get_drawer_count_zero() {
        let (_dir, db) = test_db();
        assert_eq!(db.get_drawer_count(), 0);
    }

    #[test]
    fn test_get_drawer_count_after_inserts() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r1", "c1", None, "test", None).unwrap();
        db.add_drawer("w", "r2", "c2", None, "test", None).unwrap();
        db.add_drawer("w", "r3", "c3", None, "test", None).unwrap();
        assert_eq!(db.get_drawer_count(), 3);
    }

    // ── delete_drawer ───────────────────────────────────────────────────────────

    #[test]
    fn test_delete_drawer() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "content", None, "test", None)
            .unwrap();
        assert_eq!(db.get_drawer_count(), 1);
        db.delete_drawer(&id).unwrap();
        assert_eq!(db.get_drawer_count(), 0);
    }

    #[test]
    fn test_delete_drawer_removes_fts() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "unique text", None, "test", None)
            .unwrap();
        let rowid: i64 = db
            .conn
            .query_row(
                "SELECT rowid FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        db.delete_drawer(&id).unwrap();
        let fts_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM drawers_fts WHERE rowid = ?1",
                params![rowid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_count, 0);
    }

    #[test]
    fn test_delete_nonexistent_drawer() {
        let (_dir, db) = test_db();
        let result = db.delete_drawer("nonexistent");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("DrawerNotFound"));
    }

    // ── upsert_drawer ───────────────────────────────────────────────────────────

    #[test]
    fn test_upsert_drawer_insert() {
        let (_dir, db) = test_db();
        db.upsert_drawer(
            "custom_id_1",
            "w",
            "r",
            "hello upsert",
            None,
            "test",
            None,
            None,
        )
        .unwrap();
        let count = db.get_drawer_count();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_upsert_drawer_replace() {
        let (_dir, db) = test_db();
        db.upsert_drawer(
            "custom_id_2",
            "wing_a",
            "room_a",
            "initial",
            None,
            "test",
            None,
            None,
        )
        .unwrap();
        db.upsert_drawer(
            "custom_id_2",
            "wing_b",
            "room_b",
            "updated",
            None,
            "test",
            None,
            None,
        )
        .unwrap();
        // Count should still be 1 (replaced, not added)
        assert_eq!(db.get_drawer_count(), 1);
        let (wing, room, content): (String, String, String) = db
            .conn
            .query_row(
                "SELECT wing, room, content FROM drawers WHERE id = 'custom_id_2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(wing, "wing_b");
        assert_eq!(room, "room_b");
        assert_eq!(content, "updated");
    }

    // ── FTS search ──────────────────────────────────────────────────────────────

    #[test]
    fn test_fts_search_basic() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "the quick brown fox", None, "test", None)
            .unwrap();
        db.add_drawer("w", "r", "some unrelated stuff", None, "test", None)
            .unwrap();
        let results = db
            .search("quick fox", 5, 0, None, None, None, None, None, "relevance")
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert!(!arr.is_empty());
        let first = &arr[0];
        assert!(first["content"].as_str().unwrap().contains("quick"));
    }

    #[test]
    fn test_fts_search_no_match() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "hello world", None, "test", None)
            .unwrap();
        let results = db
            .search(
                "zzzznotpresentzzzz",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert!(arr.is_empty());
    }

    #[test]
    fn test_fts_search_wing_filter() {
        let (_dir, db) = test_db();
        db.add_drawer("alpha", "r", "shared keyword", None, "test", None)
            .unwrap();
        db.add_drawer("beta", "r", "shared keyword", None, "test", None)
            .unwrap();
        let results = db
            .search(
                "shared",
                10,
                0,
                Some("alpha"),
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["wing"].as_str().unwrap(), "alpha");
    }

    #[test]
    fn test_fts_search_room_filter() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "kitchen", "recipe ingredients", None, "test", None)
            .unwrap();
        db.add_drawer("w", "garden", "planting tips", None, "test", None)
            .unwrap();
        let results = db
            .search(
                "recipe",
                10,
                0,
                None,
                Some("kitchen"),
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["room"].as_str().unwrap(), "kitchen");
    }

    #[test]
    fn test_fts_search_limit() {
        let (_dir, db) = test_db();
        for i in 0..10 {
            db.add_drawer(
                "w",
                &format!("r{i}"),
                &format!("common term {i}"),
                None,
                "test",
                None,
            )
            .unwrap();
        }
        let results = db
            .search("common", 3, 0, None, None, None, None, None, "relevance")
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert_eq!(arr.len(), 3);
    }

    // ── fts_search sanitize ─────────────────────────────────────────────────────

    #[test]
    fn test_sanitize_fts_query_multi_word() {
        assert_eq!(
            sanitize_fts_query("hello world"),
            "hello OR world".to_string()
        );
    }

    #[test]
    fn test_sanitize_fts_query_single_word() {
        assert_eq!(sanitize_fts_query("hello"), "hello".to_string());
    }

    #[test]
    fn test_sanitize_fts_query_three_words() {
        assert_eq!(sanitize_fts_query("a b c"), "a OR b OR c".to_string());
    }

    #[test]
    fn test_sanitize_fts_query_hyphenated_token_quoted() {
        // A bareword with `-` parses as `read - only` ("no such column") and
        // silently zeroes out the whole MATCH. Punctuated tokens must be quoted.
        assert_eq!(
            sanitize_fts_query("zcode read-only db"),
            r#"zcode OR "read-only" OR db"#.to_string()
        );
        assert_eq!(
            sanitize_fts_query("foo.rs bar"),
            r#""foo.rs" OR bar"#.to_string()
        );
    }

    #[test]
    fn test_sanitize_fts_query_empty() {
        assert_eq!(sanitize_fts_query(""), "".to_string());
    }

    #[test]
    fn test_sanitize_fts_query_already_has_quotes() {
        let q = r#""exact phrase""#;
        assert_eq!(sanitize_fts_query(q), q.to_string());
    }

    #[test]
    fn test_sanitize_fts_query_already_has_wildcard() {
        let q = "prefix*";
        assert_eq!(sanitize_fts_query(q), q.to_string());
    }

    #[test]
    fn test_sanitize_fts_query_already_has_and() {
        let q = "foo AND bar";
        assert_eq!(sanitize_fts_query(q), q.to_string());
    }

    #[test]
    fn test_sanitize_fts_query_already_has_or() {
        let q = "foo OR bar";
        assert_eq!(sanitize_fts_query(q), q.to_string());
    }

    #[test]
    fn test_sanitize_fts_query_already_has_parentheses() {
        let q = "(hello world)";
        assert_eq!(sanitize_fts_query(q), q.to_string());
    }

    #[test]
    fn test_sanitize_fts_query_whitespace_only() {
        // Whitespace-only input: split_whitespace yields empty vec, len=0 <= 1,
        // so the original query is returned as-is.
        assert_eq!(sanitize_fts_query("   "), "   ".to_string());
    }

    // ── bulk_replace ────────────────────────────────────────────────────────────

    #[test]
    fn test_bulk_replace_basic() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r1", "hello old world", None, "test", None)
            .unwrap();
        db.add_drawer("w", "r2", "goodbye old friend", None, "test", None)
            .unwrap();
        db.add_drawer("w", "r3", "nothing to change", None, "test", None)
            .unwrap();
        let updated = db.bulk_replace("old", "new", None, None).unwrap();
        assert_eq!(updated, 2);
        // Verify content changed
        let c1: String = db
            .conn
            .query_row(
                "SELECT content FROM drawers WHERE wing='w' AND room='r1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(c1, "hello new world");
    }

    #[test]
    fn test_bulk_replace_no_match() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "nothing here", None, "test", None)
            .unwrap();
        let updated = db.bulk_replace("zzz", "yyy", None, None).unwrap();
        assert_eq!(updated, 0);
    }

    #[test]
    fn test_bulk_replace_wing_filter() {
        let (_dir, db) = test_db();
        db.add_drawer("wing1", "r", "replace me", None, "test", None)
            .unwrap();
        db.add_drawer("wing2", "r", "replace me", None, "test", None)
            .unwrap();
        let updated = db
            .bulk_replace("replace", "done", Some("wing1"), None)
            .unwrap();
        assert_eq!(updated, 1);
    }

    // ── wing / room / taxonomy ──────────────────────────────────────────────────

    #[test]
    fn test_wing_counts() {
        let (_dir, db) = test_db();
        db.add_drawer("foo", "a", "c", None, "test", None).unwrap();
        db.add_drawer("foo", "b", "c", None, "test", None).unwrap();
        db.add_drawer("bar", "x", "c", None, "test", None).unwrap();
        let counts = db.get_wing_counts().unwrap();
        assert_eq!(counts["foo"], 2);
        assert_eq!(counts["bar"], 1);
    }

    #[test]
    fn test_room_counts() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "bedroom", "c", None, "test", None)
            .unwrap();
        db.add_drawer("w", "kitchen", "c", None, "test", None)
            .unwrap();
        db.add_drawer("w", "bedroom", "c2", None, "test", None)
            .unwrap();
        let counts = db.get_room_counts(Some("w")).unwrap();
        assert_eq!(counts["bedroom"], 2);
        assert_eq!(counts["kitchen"], 1);
    }

    #[test]
    fn test_taxonomy() {
        let (_dir, db) = test_db();
        db.add_drawer("w1", "r1", "c", None, "test", None).unwrap();
        db.add_drawer("w1", "r2", "c", None, "test", None).unwrap();
        db.add_drawer("w2", "r1", "c", None, "test", None).unwrap();
        let tax = db.get_taxonomy().unwrap();
        assert!(tax.contains_key("w1"));
        assert!(tax.contains_key("w2"));
    }

    // ── diary ───────────────────────────────────────────────────────────────────

    #[test]
    fn test_get_diary_entries_empty() {
        let (_dir, db) = test_db();
        let data = db.get_diary_entries("nonexistent", 10).unwrap();
        assert!(data.entries.is_empty());
        assert_eq!(data.total, 0);
    }

    #[test]
    fn test_get_diary_entries_with_data() {
        let (_dir, db) = test_db();
        // diary entries are filed as wing="wing_X", room="diary"
        db.add_drawer(
            "wing_testagent",
            "diary",
            "[general] logged something",
            None,
            "testagent",
            None,
        )
        .unwrap();
        db.add_drawer(
            "wing_testagent",
            "diary",
            "[code] wrote a function",
            None,
            "testagent",
            None,
        )
        .unwrap();
        let data = db.get_diary_entries("wing_testagent", 10).unwrap();
        assert_eq!(data.entries.len(), 2);
        assert_eq!(data.showing, 2);
    }

    #[test]
    fn test_get_diary_topic_parsing() {
        let (_dir, db) = test_db();
        db.add_drawer(
            "wing_testagent",
            "diary",
            "[debug] fixed a crash",
            None,
            "testagent",
            None,
        )
        .unwrap();
        let data = db.get_diary_entries("wing_testagent", 1).unwrap();
        let entry = &data.entries[0];
        assert_eq!(entry.topic, "debug");
        assert_eq!(entry.content, "fixed a crash");
    }

    // ── update_drawer ───────────────────────────────────────────────────────────

    #[test]
    fn test_update_drawer_content() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "original", None, "test", None)
            .unwrap();
        db.update_drawer(&id, "modified", None, None, None).unwrap();
        let content: String = db
            .conn
            .query_row(
                "SELECT content FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(content, "modified");
    }

    #[test]
    fn test_update_drawer_wing_and_room() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "content", None, "test", None)
            .unwrap();
        db.update_drawer(&id, "content", Some("new_wing"), Some("new_room"), None)
            .unwrap();
        let (wing, room): (String, String) = db
            .conn
            .query_row(
                "SELECT wing, room FROM drawers WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(wing, "new_wing");
        assert_eq!(room, "new_room");
    }

    #[test]
    fn test_update_drawer_nonexistent() {
        let (_dir, db) = test_db();
        let result = db.update_drawer("nonexistent", "content", None, None, None);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("DrawerNotFound"));
    }

    #[test]
    fn test_update_drawer_re_indexes_fts() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "old text here", None, "test", None)
            .unwrap();
        let _rowid: i64 = db
            .conn
            .query_row(
                "SELECT rowid FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        db.update_drawer(&id, "new refreshed content", None, None, None)
            .unwrap();
        // Search for new text via FTS
        let results = db
            .search("refreshed", 5, 0, None, None, None, None, None, "relevance")
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert!(!arr.is_empty());
        assert!(arr[0]["content"].as_str().unwrap().contains("refreshed"));
        // Old text should not match
        let old_results = db
            .search("old text", 5, 0, None, None, None, None, None, "relevance")
            .unwrap();
        assert!(old_results["results"].as_array().unwrap().is_empty());
    }

    // ── graph tools ────────────────────────────────────────────────────────────

    #[test]
    fn test_traverse_existing_room() {
        let (_dir, db) = test_db();
        // Add drawers in the same wing, different rooms
        db.add_drawer("wing_a", "room-start", "content", None, "test", None)
            .unwrap();
        db.add_drawer("wing_a", "room-alpha", "content", None, "test", None)
            .unwrap();
        db.add_drawer("wing_a", "room-beta", "content", None, "test", None)
            .unwrap();
        let result = db.traverse("room-start", 2).unwrap();
        let TraverseResult::Found { connections, .. } = result else {
            panic!("expected Found");
        };
        assert!(!connections.is_empty());
        // Start room should be at hop 0
        assert_eq!(connections[0].room, "room-start");
        assert_eq!(connections[0].hop, 0);
    }

    #[test]
    fn test_traverse_missing_room() {
        let (_dir, db) = test_db();
        let result = db.traverse("nonexistent-room", 2).unwrap();
        assert!(matches!(result, TraverseResult::NotFound { .. }));
    }

    #[test]
    fn test_traverse_respects_max_hops() {
        let (_dir, db) = test_db();
        // wing_a → rooms A,B,C  |  wing_b → rooms B,D  |  wing_c → rooms D,E,F
        db.add_drawer("wing_a", "room-a", "x", None, "test", None)
            .unwrap();
        db.add_drawer("wing_a", "room-b", "x", None, "test", None)
            .unwrap();
        db.add_drawer("wing_a", "room-c", "x", None, "test", None)
            .unwrap();
        db.add_drawer("wing_b", "room-b", "x", None, "test", None)
            .unwrap();
        db.add_drawer("wing_b", "room-d", "x", None, "test", None)
            .unwrap();
        db.add_drawer("wing_c", "room-d", "x", None, "test", None)
            .unwrap();
        db.add_drawer("wing_c", "room-e", "x", None, "test", None)
            .unwrap();
        db.add_drawer("wing_c", "room-f", "x", None, "test", None)
            .unwrap();

        // max_hops=1: room-a → room-b, room-c only (shared wing_a)
        let TraverseResult::Found {
            connections: c1, ..
        } = db.traverse("room-a", 1).unwrap()
        else {
            panic!("expected Found");
        };
        for conn in &c1 {
            assert!(conn.hop <= 1);
        }

        // max_hops=3: should reach room-e via room-a→room-b→room-d→room-e
        let TraverseResult::Found {
            connections: c3, ..
        } = db.traverse("room-a", 3).unwrap()
        else {
            panic!("expected Found");
        };
        let rooms: Vec<&str> = c3.iter().map(|c| c.room.as_str()).collect();
        assert!(rooms.contains(&"room-e"));
    }

    #[test]
    fn test_find_tunnels_between_two_wings() {
        let (_dir, db) = test_db();
        // room shared by wing_a AND wing_b
        db.add_drawer("wing_a", "bridge-room", "c", None, "test", None)
            .unwrap();
        db.add_drawer("wing_b", "bridge-room", "c", None, "test", None)
            .unwrap();
        // room only in wing_a
        db.add_drawer("wing_a", "solo-room", "c", None, "test", None)
            .unwrap();

        let result = db.find_tunnels(Some("wing_a"), Some("wing_b")).unwrap();
        assert_eq!(result.tunnels.len(), 1);
        assert_eq!(result.tunnels[0].room, "bridge-room");
    }

    #[test]
    fn test_find_tunnels_no_filter() {
        let (_dir, db) = test_db();
        db.add_drawer("wing_a", "shared", "c", None, "test", None)
            .unwrap();
        db.add_drawer("wing_b", "shared", "c", None, "test", None)
            .unwrap();

        let result = db.find_tunnels(None, None).unwrap();
        assert!(!result.tunnels.is_empty());
    }

    #[test]
    fn test_find_tunnels_no_matches() {
        let (_dir, db) = test_db();
        db.add_drawer("wing_a", "only-room", "c", None, "test", None)
            .unwrap();

        let result = db.find_tunnels(Some("wing_x"), Some("wing_y")).unwrap();
        assert!(result.tunnels.is_empty());
    }

    #[test]
    fn test_graph_stats() {
        let (_dir, db) = test_db();
        db.add_drawer("wing_a", "room1", "c", None, "test", None)
            .unwrap();
        db.add_drawer("wing_a", "room2", "c", None, "test", None)
            .unwrap();
        db.add_drawer("wing_b", "room1", "c", None, "test", None)
            .unwrap();

        let stats = db.graph_stats().unwrap();
        assert!(stats.total_rooms > 0);
        assert!(stats.total_wings > 0);
        assert!(stats.total_drawers > 0);
        assert!(stats.tunnel_rooms >= 1);
        assert!(stats.total_edges >= 1);
        assert!(!stats.rooms_per_wing.is_empty());
        assert!(!stats.top_tunnels.is_empty());
    }

    // ── recency search ─────────────────────────────────────────────────────────

    #[test]
    fn test_search_sort_by_recency() {
        let (_dir, db) = test_db();
        // Insert drawers with staggered filed_at via direct SQL (bypassing datetime('now'))
        for i in 0..5 {
            db.conn
                .execute(
                    "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        format!("recency_test_{i}"),
                        "w",
                        "r",
                        "a common keyword for search",
                        format!("2024-0{}-01 00:00:00", i + 1),
                    ],
                )
                .unwrap();
        }
        // Index in FTS
        db.conn
            .execute(
                "INSERT INTO drawers_fts(rowid, content, wing, room)
             SELECT rowid, content, wing, room FROM drawers",
                [],
            )
            .unwrap();

        let results = db
            .search(
                "common keyword",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                "recency",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert_eq!(arr.len(), 5);
        // Most recent first: 2024-05-01, then 2024-04-01, ...
        assert!(arr[0]["filed_at"].as_str().unwrap().contains("2024-05"));
        assert!(arr[4]["filed_at"].as_str().unwrap().contains("2024-01"));
    }

    #[test]
    fn test_search_sort_by_relevance_preserved() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r1", "specific rare term alpha", None, "test", None)
            .unwrap();
        db.add_drawer("w", "r2", "some other unrelated text", None, "test", None)
            .unwrap();
        let results = db
            .search("alpha", 2, 0, None, None, None, None, None, "relevance")
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert!(arr[0]["room"] == "r1");
    }

    #[test]
    fn test_search_result_includes_filed_at() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "test filed_at presence", None, "test", None)
            .unwrap();
        let results = db
            .search(
                "filed_at presence",
                1,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert!(arr[0]["filed_at"].as_str().is_some());
        assert!(!arr[0]["filed_at"].as_str().unwrap().is_empty());
    }

    #[test]
    fn test_search_source_file_filter_matches() {
        let (_dir, db) = test_db();
        db.add_drawer(
            "w",
            "r",
            "alpha unique token",
            Some("/tmp/a.rs"),
            "test",
            None,
        )
        .unwrap();
        db.add_drawer(
            "w",
            "r",
            "alpha unique token",
            Some("/tmp/b.rs"),
            "test",
            None,
        )
        .unwrap();
        let results = db
            .search_filtered(
                "alpha",
                10,
                0,
                None,
                None,
                None,
                None,
                Some("/tmp/a.rs"),
                1.5,
                None,
                "relevance",
                false,
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["source_file"].as_str().unwrap(), "/tmp/a.rs");
    }

    #[test]
    fn test_search_source_file_filter_no_match() {
        let (_dir, db) = test_db();
        db.add_drawer(
            "w",
            "r",
            "beta unique token",
            Some("/tmp/a.rs"),
            "test",
            None,
        )
        .unwrap();
        let results = db
            .search_filtered(
                "beta",
                10,
                0,
                None,
                None,
                None,
                None,
                Some("/no/such/file.rs"),
                1.5,
                None,
                "relevance",
                false,
            )
            .unwrap();
        assert_eq!(results["results"].as_array().unwrap().len(), 0);
        assert_eq!(results["total"], 0);
    }

    #[test]
    fn test_search_source_file_applies_to_fts_fallback() {
        let (_dir, mut db) = test_db();
        db.vector_disabled = true;
        db.add_drawer(
            "w",
            "r",
            "gamma unique token",
            Some("/tmp/c.rs"),
            "test",
            None,
        )
        .unwrap();
        db.add_drawer(
            "w",
            "r",
            "gamma unique token",
            Some("/tmp/d.rs"),
            "test",
            None,
        )
        .unwrap();
        let results = db
            .search_filtered(
                "gamma",
                10,
                0,
                None,
                None,
                None,
                None,
                Some("/tmp/c.rs"),
                1.5,
                None,
                "relevance",
                false,
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["source_file"].as_str().unwrap(), "/tmp/c.rs");
    }

    #[test]
    fn test_hybrid_results_include_source_file_and_score() {
        let (_dir, db) = test_db();
        db.add_drawer(
            "w",
            "r",
            "delta unique token for source",
            Some("/src/delta.rs"),
            "test",
            None,
        )
        .unwrap();
        let results = db
            .search(
                "delta unique",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let hit = &results["results"].as_array().unwrap()[0];
        assert_eq!(hit["source_file"].as_str().unwrap(), "/src/delta.rs");
        assert!(hit.get("rank").is_some());
        assert!(hit.get("id").is_some());
    }

    #[test]
    fn test_max_distance_zero_disables_filter() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "epsilon unique token", None, "test", None)
            .unwrap();
        let results = db
            .search_filtered(
                "epsilon",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                0.0,
                None,
                "relevance",
                false,
            )
            .unwrap();
        assert!(!results["results"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_max_distance_drops_far_vector_hits() {
        let (_dir, db) = test_db();
        db.add_drawer(
            "w",
            "r",
            "the complete opposite of the query topic about cooking recipes",
            None,
            "test",
            None,
        )
        .unwrap();
        // Without an embedder this is FTS-only; unrelated text must not match.
        let results = db
            .search_filtered(
                "quantum chromodynamics lattice",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                0.3,
                None,
                "relevance",
                false,
            )
            .unwrap();
        assert!(results["results"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_keyword_overlap_boosts_verbatim_match() {
        let (_dir, db) = test_db();
        db.add_drawer(
            "w",
            "a",
            "we decided to switch to graphql last quarter",
            None,
            "test",
            None,
        )
        .unwrap();
        db.add_drawer(
            "w",
            "b",
            "api transport layer discussion without those tokens",
            None,
            "test",
            None,
        )
        .unwrap();
        let results = db
            .search(
                "switch to graphql",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert!(!arr.is_empty());
        assert_eq!(arr[0]["room"].as_str().unwrap(), "a");
    }

    #[test]
    fn test_keyword_overlap_no_tokens_does_not_nan() {
        let overlap = keyword_overlap("the a an", "hello world");
        assert!(overlap.is_finite());
        assert_eq!(overlap, 0.0);
    }

    #[test]
    fn test_quoted_phrase_boosts_exact_span() {
        let (_dir, db) = test_db();
        db.add_drawer(
            "w",
            "exact",
            "notes about sexual health screening protocol",
            None,
            "test",
            None,
        )
        .unwrap();
        db.add_drawer(
            "w",
            "loose",
            "sexual wellness and community health remarks",
            None,
            "test",
            None,
        )
        .unwrap();
        let results = db
            .search(
                "what about 'sexual health'",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert!(!arr.is_empty());
        assert_eq!(arr[0]["room"].as_str().unwrap(), "exact");
    }

    #[test]
    fn test_quoted_phrase_absent_no_crash() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "plain unquoted search text", None, "test", None)
            .unwrap();
        let results = db
            .search(
                "plain unquoted",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        assert!(!results["results"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_equal_rrf_prefers_newer_filed_at() {
        let (_dir, db) = test_db();
        db.conn
            .execute(
                "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES (?1, 'w', 'old', ?2, ?3)",
                params!["id_old", "identical tiebreak content xyz", "2020-01-01 00:00:00"],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES (?1, 'w', 'new', ?2, ?3)",
                params!["id_new", "identical tiebreak content xyz", "2026-01-01 00:00:00"],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO drawers_fts(rowid, content, wing, room)
                 SELECT rowid, content, wing, room FROM drawers",
                [],
            )
            .unwrap();
        let results = db
            .search(
                "identical tiebreak",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert!(arr.len() >= 2);
        assert_eq!(arr[0]["room"].as_str().unwrap(), "new");
    }

    #[test]
    fn test_parse_filed_at_age_now() {
        // A date far in the future should give large negative age, but we clamp to 0
        let age = parse_filed_at_age("2099-01-01 00:00:00", 1_000_000_000.0);
        assert!(age.is_none() || age.unwrap() == 0.0);
    }

    #[test]
    fn test_parse_filed_at_age_past() {
        // 2020-01-01 00:00:00 relative to now should be > 0
        let age = parse_filed_at_age("2020-01-01 00:00:00", 2_000_000_000.0);
        assert!(age.is_some());
        assert!(age.unwrap() > 0.0);
    }

    #[test]
    fn test_parse_filed_at_age_empty() {
        assert!(parse_filed_at_age("", 0.0).is_none());
    }

    // ── list_recent ────────────────────────────────────────────────────────────

    #[test]
    fn test_list_recent_order() {
        let (_dir, db) = test_db();
        for i in 1..=3 {
            db.conn
                .execute(
                    "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES (?1, 'w', 'r', ?2, ?3)",
                    params![
                        format!("recent_{i}"),
                        format!("content {i}"),
                        format!("2024-01-0{i} 00:00:00"),
                    ],
                )
                .unwrap();
        }
        let results = db.list_recent(5, None, None).unwrap();
        assert_eq!(results.len(), 3);
        // Newest first
        assert!(results[0].filed_at.contains("2024-01-03"));
    }

    #[test]
    fn test_list_recent_since() {
        let (_dir, db) = test_db();
        db.conn
            .execute(
                "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES ('old', 'w', 'r', 'c', '2023-06-01 00:00:00')",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES ('new', 'w', 'r', 'c', '2024-06-01 00:00:00')",
                [],
            )
            .unwrap();
        let results = db.list_recent(5, None, Some("2024-01-01")).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "new");
    }

    // ── sync state ────────────────────────────────────────────────────────────

    #[test]
    fn test_sync_state_default() {
        let (_dir, db) = test_db();
        assert_eq!(db.get_sync_state("test_source"), 0);
    }

    #[test]
    fn test_sync_state_set_and_get() {
        let (_dir, db) = test_db();
        db.set_sync_state("test_source", 1234567890).unwrap();
        assert_eq!(db.get_sync_state("test_source"), 1234567890);
    }

    #[test]
    fn test_sync_state_replace() {
        let (_dir, db) = test_db();
        db.set_sync_state("test_source", 100).unwrap();
        db.set_sync_state("test_source", 200).unwrap();
        assert_eq!(db.get_sync_state("test_source"), 200);
    }

    // ── input validation & edge cases ──────────────────────────────────────────

    #[test]
    fn test_search_falls_back_to_fts() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "should find this via fts", None, "test", None)
            .unwrap();
        let r = db
            .search(
                "should find",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        assert!(!r["results"].as_array().unwrap().is_empty());
    }

    // ── tunnel CRUD ────────────────────────────────────────────────────────────

    #[test]
    fn test_create_tunnel() {
        let (_dir, db) = test_db();
        let id = db
            .create_tunnel("wing_a", "room1", "wing_b", "room2", "")
            .unwrap();
        assert!(id.starts_with("tunnel_"));
    }

    #[test]
    fn test_create_tunnel_idempotent() {
        let (_dir, db) = test_db();
        let id1 = db
            .create_tunnel("wing_a", "room1", "wing_b", "room2", "")
            .unwrap();
        let id2 = db
            .create_tunnel("wing_a", "room1", "wing_b", "room2", "")
            .unwrap();
        assert_eq!(id1, id2);
    }

    #[test]
    fn test_list_tunnels_filtered() {
        let (_dir, db) = test_db();
        db.create_tunnel("wing_a", "r1", "wing_b", "r2", "")
            .unwrap();
        db.create_tunnel("wing_c", "r3", "wing_d", "r4", "")
            .unwrap();
        let result = db.list_tunnels(Some("wing_a")).unwrap();
        assert_eq!(result.tunnels.len(), 1);
    }

    #[test]
    fn test_delete_tunnel() {
        let (_dir, db) = test_db();
        let id = db.create_tunnel("a", "r1", "b", "r2", "").unwrap();
        assert!(db.delete_tunnel(&id).is_ok());
        assert!(db.delete_tunnel(&id).is_err());
    }

    #[test]
    fn test_follow_tunnels() {
        let (_dir, db) = test_db();
        db.create_tunnel("wing_a", "room_x", "wing_b", "room_y", "")
            .unwrap();
        let result = db.follow_tunnels("wing_a", "room_x").unwrap();
        assert!(!result.tunnels.is_empty());
    }

    // ── drawer CRUD ────────────────────────────────────────────────────────────

    #[test]
    fn test_get_drawer() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "full content here", None, "test", None)
            .unwrap();
        let result = db.get_drawer(&id).unwrap();
        assert_eq!(result.content, "full content here");
        assert_eq!(result.wing, "w");
    }

    #[test]
    fn test_get_drawer_not_found() {
        let (_dir, db) = test_db();
        assert!(db.get_drawer("nonexistent").is_err());
    }

    #[test]
    fn test_list_drawers_pagination() {
        let (_dir, db) = test_db();
        for i in 0..5 {
            db.conn.execute(
                "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES (?1, 'w', 'r', 'c', ?2)",
                params![format!("dl_{i}"), format!("2024-01-0{} 00:00:00", i + 1)],
            )
            .unwrap();
        }
        let result = db.list_drawers(None, None, 2, 0).unwrap();
        assert_eq!(result.total, 5);
        assert_eq!(result.limit, 2);
        assert_eq!(result.offset, 0);
        assert_eq!(result.drawers.len(), 2);
    }

    #[test]
    fn test_search_offset_beyond_total() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "test", None, "test", None).unwrap();
        let r = db
            .search("test", 5, 100, None, None, None, None, None, "relevance")
            .unwrap();
        assert_eq!(r["results"].as_array().unwrap().len(), 0);
        assert!(r["total"].as_i64().unwrap() > 0);
    }

    #[test]
    fn test_fts_search_unicode_query() {
        let (_dir, db) = test_db();
        // Default FTS5 tokenizer may not segment CJK — verify it doesn't panic
        db.add_drawer("w", "r", "hello 世界 test", None, "test", None)
            .unwrap();
        let r = db
            .search("hello", 5, 0, None, None, None, None, None, "relevance")
            .unwrap();
        assert!(!r["results"].as_array().unwrap().is_empty());
    }

    // ── performance smoke test ─────────────────────────────────────────────────

    #[test]
    fn test_search_latency_budget() {
        let (_dir, db) = test_db();
        let n = 2000;
        for i in 0..n {
            db.add_drawer(
                "wing",
                &format!("r{i}"),
                &format!("unique term {i} some filler for realistic perf testing"),
                None,
                "test",
                None,
            )
            .unwrap();
        }
        let start = std::time::Instant::now();
        let _ = db
            .search(
                "unique term",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let ms = start.elapsed().as_millis();
        assert!(ms < 500, "search latency {ms}ms exceeds budget");
    }

    // ── vec0 health ────────────────────────────────────────────────────────────

    #[test]
    fn test_vec0_health_on_fresh_db() {
        let (_dir, db) = test_db();
        let health = db.vec0_health();
        assert_eq!(health.drawer_count, 0);
        assert_eq!(health.embedded_count, 0);
    }

    #[test]
    fn test_vec0_health_after_adds() {
        let (_dir, db) = test_db();
        for i in 0..5 {
            db.add_drawer("w", &format!("r{i}"), "content", None, "test", None)
                .unwrap();
        }
        // Fresh adds don't embed (no embedder), so gap should be 100%
        let health = db.vec0_health();
        assert_eq!(health.drawer_count, 5);
        // embedded_count will be 0 without embedder in tests
        assert!(health.gap_pct >= 0.0);
    }

    // ── integration-style cross-tool tests ─────────────────────────────────────

    #[test]
    fn test_integrity_check_healthy() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "content", None, "test", None)
            .unwrap();
        let result = db.integrity_check().unwrap();
        assert!(result.counts.drawers >= 1);
        assert!(result.issues.is_empty() || result.counts.fts_rows >= 1);
    }

    #[test]
    fn test_add_search_delete_workflow() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer(
                "wing_a",
                "notes",
                "meeting about Q3 budget",
                None,
                "tester",
                None,
            )
            .unwrap();
        // Search should find it
        let r = db
            .search("Q3 budget", 5, 0, None, None, None, None, None, "relevance")
            .unwrap();
        assert!(!r["results"].as_array().unwrap().is_empty());
        // Delete should remove it
        db.delete_drawer(&id).unwrap();
        let r2 = db
            .search("Q3 budget", 5, 0, None, None, None, None, None, "relevance")
            .unwrap();
        assert!(r2["results"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_create_tunnel_then_follow() {
        let (_dir, db) = test_db();
        db.add_drawer(
            "wing_a",
            "room_x",
            "shared concept alpha",
            None,
            "test",
            None,
        )
        .unwrap();
        db.add_drawer("wing_b", "room_y", "reference to alpha", None, "test", None)
            .unwrap();
        db.create_tunnel("wing_a", "room_x", "wing_b", "room_y", "concept-link")
            .unwrap();
        let result = db.follow_tunnels("wing_a", "room_x").unwrap();
        assert!(!result.tunnels.is_empty());
    }

    #[test]
    fn test_bulk_replace_preserves_search() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r1", "foobarquux oldname here", None, "test", None)
            .unwrap();
        db.add_drawer("w", "r2", "foobarquux oldname there", None, "test", None)
            .unwrap();
        db.bulk_replace("oldname", "newname", None, None).unwrap();
        // Search for old unique term should return nothing
        let r = db
            .search("oldname", 5, 0, None, None, None, None, None, "relevance")
            .unwrap();
        assert!(r["results"].as_array().unwrap().is_empty());
        // Search for new term should find both
        let r2 = db
            .search("newname", 10, 0, None, None, None, None, None, "relevance")
            .unwrap();
        assert_eq!(r2["results"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_list_drawers_after_add() {
        let (_dir, db) = test_db();
        for i in 0..3 {
            db.add_drawer("w", "r", &format!("item {i}"), None, "test", None)
                .unwrap();
        }
        let result = db.list_drawers(None, None, 10, 0).unwrap();
        assert_eq!(result.total, 3);
        assert_eq!(result.drawers.len(), 3);
    }

    #[test]
    fn test_upsert_drawer_then_get() {
        let (_dir, db) = test_db();
        db.upsert_drawer("my-id", "w", "r", "original", None, "test", None, None)
            .unwrap();
        let r = db.get_drawer("my-id").unwrap();
        assert_eq!(r.content, "original");
        // Upsert (replace)
        db.upsert_drawer("my-id", "w", "r", "updated!", None, "test", None, None)
            .unwrap();
        let r2 = db.get_drawer("my-id").unwrap();
        assert_eq!(r2.content, "updated!");
    }

    #[test]
    fn test_checkpoint_files_non_duplicates() {
        let (_dir, db) = test_db();
        let items = vec![
            CheckpointItem {
                wing: "w".into(),
                room: "r".into(),
                content: "first unique checkpoint".into(),
            },
            CheckpointItem {
                wing: "w".into(),
                room: "r".into(),
                content: "second unique checkpoint".into(),
            },
        ];
        let cp = db.checkpoint(&items, 0.9, "test", None);
        assert_eq!(cp.added.len(), 2);
        assert!(cp.duplicates.is_empty());
        assert!(cp.errors.is_empty());
    }

    #[test]
    fn test_checkpoint_skips_duplicates() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "already filed unique body", None, "test", None)
            .unwrap();
        let items = vec![CheckpointItem {
            wing: "w".into(),
            room: "r".into(),
            content: "already filed unique body".into(),
        }];
        let cp = db.checkpoint(&items, 0.9, "test", None);
        assert!(cp.added.is_empty());
        assert_eq!(cp.duplicates.len(), 1);
        assert!(cp.errors.is_empty());
    }

    #[test]
    fn test_checkpoint_partial_item_error_does_not_abort_others() {
        let (_dir, db) = test_db();
        let items = vec![
            CheckpointItem {
                wing: "ok".into(),
                room: "r".into(),
                content: "good item".into(),
            },
            CheckpointItem {
                wing: String::new(),
                room: "r".into(),
                content: "bad item".into(),
            },
        ];
        let cp = db.checkpoint(&items, 0.9, "test", None);
        assert_eq!(cp.added.len(), 1);
        assert_eq!(cp.errors.len(), 1);
    }

    #[test]
    fn test_delete_by_source_dry_run_does_not_delete() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "src content", Some("/tmp/x.rs"), "test", None)
            .unwrap();
        let result = db.delete_by_source("/tmp/x.rs", true).unwrap();
        assert!(result.dry_run);
        assert_eq!(result.match_count, Some(1));
        assert_eq!(db.get_drawer_count(), 1);
    }

    #[test]
    fn test_delete_by_source_commit_removes_drawers_and_vectors() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "src content two", Some("/tmp/y.rs"), "test", None)
            .unwrap();
        let result = db.delete_by_source("/tmp/y.rs", false).unwrap();
        assert_eq!(result.deleted, Some(1));
        assert_eq!(db.get_drawer_count(), 0);
    }

    #[test]
    fn test_delete_by_source_no_match() {
        let (_dir, db) = test_db();
        let result = db.delete_by_source("/no/such.rs", false).unwrap();
        assert_eq!(result.deleted, Some(0));
        assert!(result.success);
    }

    #[test]
    fn test_sync_dry_run_missing() {
        let dir = tempfile::TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sibling.rs"), "fn ok() {}").unwrap();
        let missing = proj.join("gone.rs");
        let db = Database::open(dir.path().join("palace").to_str().unwrap()).unwrap();
        db.add_drawer(
            "w",
            "r",
            "gone",
            Some(missing.to_str().unwrap()),
            "test",
            None,
        )
        .unwrap();
        let result = db.sync_sources(false, None, None).unwrap();
        assert_eq!(result.missing, 1);
        assert_eq!(result.deleted, 0);
        assert_eq!(db.get_drawer_count(), 1);
    }

    #[test]
    fn test_sync_apply_deletes_missing() {
        let dir = tempfile::TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sibling.rs"), "fn ok() {}").unwrap();
        let missing = proj.join("file2.rs");
        let db = Database::open(dir.path().join("palace").to_str().unwrap()).unwrap();
        db.add_drawer(
            "w",
            "r",
            "gone2",
            Some(missing.to_str().unwrap()),
            "test",
            None,
        )
        .unwrap();
        let result = db.sync_sources(true, None, None).unwrap();
        assert_eq!(result.deleted, 1);
        assert_eq!(db.get_drawer_count(), 0);
    }

    #[test]
    fn test_sync_keeps_existing_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("keep.rs");
        std::fs::write(&path, "fn main() {}").unwrap();
        let db = Database::open(dir.path().join("palace").to_str().unwrap()).unwrap();
        db.add_drawer(
            "w",
            "r",
            "keep me",
            Some(path.to_str().unwrap()),
            "test",
            None,
        )
        .unwrap();
        let result = db.sync_sources(true, None, None).unwrap();
        assert_eq!(result.kept, 1);
        assert_eq!(result.deleted, 0);
        assert_eq!(db.get_drawer_count(), 1);
    }

    #[test]
    fn test_create_tunnel_stores_drawer_ids() {
        let (_dir, db) = test_db();
        let id = db
            .create_tunnel_ex("wa", "ra", "wb", "rb", "lab", Some("d1"), Some("d2"))
            .unwrap();
        let (s, t): (String, String) = db
            .conn
            .query_row(
                "SELECT source_drawer_id, target_drawer_id FROM tunnels WHERE id=?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(s, "d1");
        assert_eq!(t, "d2");
    }

    #[test]
    fn test_open_backfills_authored_at_from_filed_at() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        {
            let db = Database::open(&path).unwrap();
            db.add_drawer("w", "r", "backfill me", None, "test", None)
                .unwrap();
            db.conn
                .execute("UPDATE drawers SET authored_at = NULL", [])
                .unwrap();
        }
        let db = Database::open(&path).unwrap();
        let n: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM drawers WHERE authored_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn test_add_drawer_accepts_authored_at_override() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "authored override", None, "test", None)
            .unwrap();
        db.set_authored_at(&id, "2020-02-02 00:00:00").unwrap();
        let at: String = db
            .conn
            .query_row(
                "SELECT authored_at FROM drawers WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(at, "2020-02-02 00:00:00");
    }

    #[test]
    fn test_equal_score_prefers_authored_at_over_filed_at() {
        let (_dir, db) = test_db();
        db.conn.execute(
            "INSERT INTO drawers (id, wing, room, content, filed_at, authored_at) VALUES ('old', 'w', 'old', 'tiebreak authored xyz', '2026-01-01 00:00:00', '2010-01-01 00:00:00')",
            [],
        ).unwrap();
        db.conn.execute(
            "INSERT INTO drawers (id, wing, room, content, filed_at, authored_at) VALUES ('new', 'w', 'new', 'tiebreak authored xyz', '2020-01-01 00:00:00', '2025-01-01 00:00:00')",
            [],
        ).unwrap();
        db.conn.execute(
            "INSERT INTO drawers_fts(rowid, content, wing, room) SELECT rowid, content, wing, room FROM drawers",
            [],
        ).unwrap();
        let r = db
            .search(
                "tiebreak authored",
                5,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        assert_eq!(r["results"][0]["room"], "new");
    }

    #[test]
    fn test_list_drawers_since_before() {
        let (_dir, db) = test_db();
        db.conn.execute(
            "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES ('a', 'w', 'r', 'c', '2024-01-01 00:00:00')",
            [],
        ).unwrap();
        db.conn.execute(
            "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES ('b', 'w', 'r', 'c', '2024-06-01 00:00:00')",
            [],
        ).unwrap();
        db.conn.execute(
            "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES ('c', 'w', 'r', 'c', '2025-01-01 00:00:00')",
            [],
        ).unwrap();
        let r = db
            .list_drawers_range(
                None,
                None,
                10,
                0,
                Some("2024-03-01"),
                Some("2024-12-01"),
                false,
            )
            .unwrap();
        assert_eq!(r.total, 1);
        assert_eq!(r.drawers[0].id, "b");
    }

    #[test]
    fn test_busy_timeout_is_set() {
        let (_dir, db) = test_db();
        let timeout: i64 = db
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
    }

    #[test]
    fn test_with_busy_retry_retries_on_busy() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let attempts = AtomicU32::new(0);
        let result = with_busy_retry(|| {
            let n = attempts.fetch_add(1, Ordering::SeqCst);
            if n < 2 {
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error {
                        code: rusqlite::ErrorCode::DatabaseBusy,
                        extended_code: 5,
                    },
                    None,
                ))
            } else {
                Ok(42)
            }
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn test_concurrent_mixed_ops() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_str().unwrap().to_string();
        let db = Database::open(&path).unwrap();
        db.add_drawer("w", "r", "concurrent seed", None, "test", None)
            .unwrap();
        let db_path = dir.path().join("palace.db").to_string_lossy().to_string();
        std::thread::scope(|s| {
            let p1 = db_path.clone();
            let p2 = db_path.clone();
            s.spawn(move || {
                let c = rusqlite::Connection::open(&p1).unwrap();
                c.busy_timeout(std::time::Duration::from_millis(5000))
                    .unwrap();
                let _ = c.execute(
                    "INSERT INTO drawers (id, wing, room, content, filed_at) VALUES ('t1', 'w', 'r', 'thread write', datetime('now'))",
                    [],
                );
            });
            s.spawn(move || {
                let c = rusqlite::Connection::open(&p2).unwrap();
                c.busy_timeout(std::time::Duration::from_millis(5000))
                    .unwrap();
                let _: i64 = c
                    .query_row("SELECT COUNT(*) FROM drawers", [], |r| r.get(0))
                    .unwrap_or(0);
            });
        });
        assert!(db.get_drawer_count() >= 1);
    }

    fn drawer_cols(db: &Database) -> Vec<String> {
        db.conn
            .prepare("PRAGMA table_info(drawers)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
    }

    fn set_expires_sql(db: &Database, id: &str, modifier: &str) {
        db.conn
            .execute(
                &format!(
                    "UPDATE drawers SET expires_at = datetime('now', '{modifier}') WHERE id = ?1"
                ),
                params![id],
            )
            .unwrap();
    }

    // ── Phase 22: expires_at ──────────────────────────────────────────────────

    #[test]
    fn test_open_adds_expires_at_column() {
        let (_dir, db) = test_db();
        assert!(drawer_cols(&db).contains(&"expires_at".to_string()));

        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("palace.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE drawers (
                    id TEXT PRIMARY KEY,
                    wing TEXT NOT NULL,
                    room TEXT NOT NULL,
                    content TEXT NOT NULL,
                    source_file TEXT,
                    added_by TEXT,
                    filed_at DATETIME
                );",
            )
            .unwrap();
        }
        let legacy = Database::open(dir.path().to_str().unwrap()).unwrap();
        assert!(drawer_cols(&legacy).contains(&"expires_at".to_string()));
    }

    #[test]
    fn test_open_migration_idempotent() {
        let dir = TempDir::new().unwrap();
        let p = dir.path().to_str().unwrap();
        {
            let _db = Database::open(p).unwrap();
        }
        let db = Database::open(p).unwrap();
        assert_eq!(
            drawer_cols(&db)
                .iter()
                .filter(|c| *c == "expires_at")
                .count(),
            1
        );
    }

    #[test]
    fn test_open_does_not_claim_writer_lock() {
        // Phase 28: Database::open must not hold the process writer flock —
        // a resident MCP server would otherwise starve CLI writers forever.
        let dir = TempDir::new().unwrap();
        let p = dir.path().to_str().unwrap();
        let db1 = Database::open(p).unwrap();
        // Another writer can acquire the lock while db1 is alive…
        let guard = crate::lock::try_acquire(p).unwrap();
        // …and a second Database opens fine concurrently (WAL readers/writers).
        let db2 = Database::open(p).unwrap();
        drop(guard);
        // Both connections are live and usable.
        assert!(db1.get_drawer_count() >= 0);
        assert!(db2.get_drawer_count() >= 0);
    }

    #[test]
    fn test_add_drawer_stores_expires_at() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer_ex(
                "w",
                "r",
                "ttl content",
                None,
                "test",
                None,
                Some("2027-01-01T00:00:00Z"),
            )
            .unwrap();
        let got: Option<String> = db
            .conn
            .query_row(
                "SELECT expires_at FROM drawers WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        let got = got.unwrap();
        assert!(got.starts_with("2027-01-01"), "stored expires_at={got}");
    }

    #[test]
    fn test_add_drawer_default_null_expires_at() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "no ttl", None, "test", None)
            .unwrap();
        let got: Option<String> = db
            .conn
            .query_row(
                "SELECT expires_at FROM drawers WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(got.is_none());
    }

    #[test]
    fn test_search_excludes_expired_drawer() {
        let (_dir, db) = test_db();
        let live = db
            .add_drawer("w", "r", "expirium livewidget unique", None, "test", None)
            .unwrap();
        let dead = db
            .add_drawer("w", "r", "expirium deadwidget unique", None, "test", None)
            .unwrap();
        set_expires_sql(&db, &dead, "-1 day");
        let results = db
            .search(
                "expirium unique",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let ids: Vec<&str> = results["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert!(ids.contains(&live.as_str()));
        assert!(!ids.contains(&dead.as_str()));
    }

    #[test]
    fn test_search_fts_fallback_excludes_expired() {
        let (_dir, mut db) = test_db();
        db.vector_disabled = true;
        let live = db
            .add_drawer("w", "r", "ftsexpiry livealpha unique", None, "test", None)
            .unwrap();
        let dead = db
            .add_drawer("w", "r", "ftsexpiry deadalpha unique", None, "test", None)
            .unwrap();
        set_expires_sql(&db, &dead, "-1 day");
        let results = db
            .search(
                "ftsexpiry unique",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let ids: Vec<&str> = results["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert!(ids.contains(&live.as_str()));
        assert!(!ids.contains(&dead.as_str()));
    }

    #[test]
    fn test_hybrid_search_excludes_expired() {
        let (_dir, db) = test_db();
        let live = db
            .add_drawer("w", "r", "hybexpiry livebeta unique", None, "test", None)
            .unwrap();
        let dead = db
            .add_drawer("w", "r", "hybexpiry deadbeta unique", None, "test", None)
            .unwrap();
        set_expires_sql(&db, &dead, "-1 day");
        let results = db
            .search(
                "hybexpiry unique",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "hybrid",
            )
            .unwrap();
        let ids: Vec<&str> = results["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert!(ids.contains(&live.as_str()));
        assert!(!ids.contains(&dead.as_str()));
    }

    #[test]
    fn test_list_drawers_excludes_expired() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "list live", None, "test", None)
            .unwrap();
        let dead = db
            .add_drawer("w", "r", "list dead", None, "test", None)
            .unwrap();
        set_expires_sql(&db, &dead, "-1 day");
        let listed = db.list_drawers(Some("w"), Some("r"), 20, 0).unwrap();
        let ids: Vec<&str> = listed.drawers.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(listed.total, 1);
        assert!(!ids.contains(&dead.as_str()));
    }

    #[test]
    fn test_taxonomy_and_status_exclude_expired() {
        let (_dir, db) = test_db();
        db.add_drawer("taxw", "r", "tax live", None, "test", None)
            .unwrap();
        let dead = db
            .add_drawer("taxw", "r", "tax dead", None, "test", None)
            .unwrap();
        set_expires_sql(&db, &dead, "-1 day");
        let tax = db.get_taxonomy().unwrap();
        assert_eq!(tax["taxw"]["r"], 1);
        let wings = db.get_wing_counts().unwrap();
        assert_eq!(wings["taxw"], 1);
        assert_eq!(db.get_live_drawer_count(), 1);
        assert_eq!(db.get_drawer_count(), 2);
    }

    #[test]
    fn test_boundary_expires_at_now_is_expired() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "boundary expiry unique", None, "test", None)
            .unwrap();
        db.conn
            .execute(
                "UPDATE drawers SET expires_at = datetime('now') WHERE id = ?1",
                params![id],
            )
            .unwrap();
        let results = db
            .search(
                "boundary expiry unique",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let ids: Vec<&str> = results["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert!(!ids.contains(&id.as_str()));
    }

    #[test]
    fn test_include_expired_returns_both() {
        let (_dir, db) = test_db();
        let live = db
            .add_drawer("w", "r", "inclexpiry livegamma unique", None, "test", None)
            .unwrap();
        let dead = db
            .add_drawer("w", "r", "inclexpiry deadgamma unique", None, "test", None)
            .unwrap();
        set_expires_sql(&db, &dead, "-1 day");
        let results = db
            .search_filtered(
                "inclexpiry unique",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                1.5,
                None,
                "relevance",
                true,
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        let ids: Vec<&str> = arr.iter().filter_map(|r| r["id"].as_str()).collect();
        assert!(ids.contains(&live.as_str()));
        assert!(ids.contains(&dead.as_str()));
        let dead_hit = arr.iter().find(|r| r["id"] == dead).unwrap();
        assert_eq!(dead_hit["expired"], json!(true));
        let listed = db
            .list_drawers_range(Some("w"), Some("r"), 20, 0, None, None, true)
            .unwrap();
        assert_eq!(listed.total, 2);
        let dead_list = listed.drawers.iter().find(|r| r.id == dead).unwrap();
        assert_eq!(dead_list.expired, Some(true));
    }

    #[test]
    fn test_purge_expired_dry_run_does_not_delete() {
        let (_dir, db) = test_db();
        let dead = db
            .add_drawer("w", "r", "purge dry", None, "test", None)
            .unwrap();
        set_expires_sql(&db, &dead, "-1 day");
        let result = db.purge_expired(true).unwrap();
        assert!(result.dry_run);
        assert_eq!(result.match_count, Some(1));
        assert!(result.sample.as_ref().unwrap().len() <= 5);
        assert!(result.hint.is_some());
        let still: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM drawers WHERE id=?1",
                params![dead],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still, 1);
    }

    #[test]
    fn test_purge_expired_commit_removes_rows_and_vectors() {
        let (_dir, db) = test_db();
        let dead = db
            .add_drawer("w", "r", "purge commit", None, "test", None)
            .unwrap();
        let live = db
            .add_drawer("w", "r", "purge keep", None, "test", None)
            .unwrap();
        set_expires_sql(&db, &dead, "-1 day");
        let result = db.purge_expired(false).unwrap();
        assert!(!result.dry_run);
        assert_eq!(result.purged, Some(1));
        let dead_n: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM drawers WHERE id=?1",
                params![dead],
                |r| r.get(0),
            )
            .unwrap();
        let live_n: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM drawers WHERE id=?1",
                params![live],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dead_n, 0);
        assert_eq!(live_n, 1);
    }

    #[test]
    fn test_purge_expired_nothing_to_purge() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "still live", None, "test", None)
            .unwrap();
        let result = db.purge_expired(false).unwrap();
        assert!(result.success);
        assert_eq!(result.purged, Some(0));
    }

    fn set_filed(db: &Database, id: &str, ts: &str) {
        db.conn
            .execute(
                "UPDATE drawers SET filed_at = ?1, authored_at = ?1 WHERE id = ?2",
                params![ts, id],
            )
            .unwrap();
    }

    #[test]
    fn test_near_duplicate_hits_annotated() {
        let (_dir, db) = test_db();
        let older = db
            .add_drawer(
                "w",
                "old",
                "contradictiontoken the user prefers tea in the morning",
                None,
                "t",
                None,
            )
            .unwrap();
        let newer = db
            .add_drawer(
                "w",
                "new",
                "contradictiontoken the user prefers tea in the morning",
                None,
                "t",
                None,
            )
            .unwrap();
        set_filed(&db, &older, "2020-01-01 00:00:00");
        set_filed(&db, &newer, "2025-01-01 00:00:00");
        let results = db
            .search(
                "contradictiontoken prefers tea",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        let old_hit = arr.iter().find(|r| r["id"] == older).unwrap();
        assert_eq!(old_hit["possibly_superseded_by"], json!(newer));
        let new_hit = arr.iter().find(|r| r["id"] == newer).unwrap();
        assert!(new_hit.get("possibly_superseded_by").is_none());
    }

    #[test]
    fn test_distinct_hits_not_annotated() {
        let (_dir, db) = test_db();
        db.add_drawer(
            "w",
            "a",
            "distincttoken apples oranges banana smoothie",
            None,
            "t",
            None,
        )
        .unwrap();
        db.add_drawer(
            "w",
            "b",
            "distincttoken quantum chromodynamics lattice gauge",
            None,
            "t",
            None,
        )
        .unwrap();
        let results = db
            .search(
                "distincttoken",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        for hit in results["results"].as_array().unwrap() {
            assert!(
                hit.get("possibly_superseded_by").is_none(),
                "unexpected annotation {hit}"
            );
        }
    }

    #[test]
    fn test_same_day_duplicates_not_annotated() {
        let (_dir, db) = test_db();
        let a = db
            .add_drawer(
                "w",
                "a",
                "samedaytoken the user prefers tea in the morning",
                None,
                "t",
                None,
            )
            .unwrap();
        let b = db
            .add_drawer(
                "w",
                "b",
                "samedaytoken the user prefers tea in the morning",
                None,
                "t",
                None,
            )
            .unwrap();
        set_filed(&db, &a, "2026-01-01 10:00:00");
        set_filed(&db, &b, "2026-01-01 18:00:00");
        let results = db
            .search(
                "samedaytoken prefers tea",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        for hit in results["results"].as_array().unwrap() {
            assert!(hit.get("possibly_superseded_by").is_none());
        }
    }

    #[test]
    fn test_annotation_bounded_to_top10() {
        let (_dir, db) = test_db();
        let mut ids = Vec::new();
        for i in 0..15 {
            let id = db
                .add_drawer(
                    "w",
                    &format!("r{i:02}"),
                    "boundtoken the user prefers tea in the morning",
                    None,
                    "t",
                    None,
                )
                .unwrap();
            set_filed(&db, &id, &format!("2020-01-{:02} 00:00:00", i + 1));
            ids.push(id);
        }
        let results = db
            .search(
                "boundtoken prefers tea",
                15,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let arr = results["results"].as_array().unwrap();
        assert!(arr.len() >= 11);
        for hit in arr.iter().skip(10) {
            assert!(
                hit.get("possibly_superseded_by").is_none(),
                "index 10+ annotated: {hit}"
            );
        }
    }

    #[test]
    fn test_annotation_does_not_change_order() {
        let (_dir, db) = test_db();
        let older = db
            .add_drawer(
                "w",
                "old",
                "ordertoken the user prefers tea in the morning",
                None,
                "t",
                None,
            )
            .unwrap();
        let newer = db
            .add_drawer(
                "w",
                "new",
                "ordertoken the user prefers tea in the morning",
                None,
                "t",
                None,
            )
            .unwrap();
        set_filed(&db, &older, "2020-01-01 00:00:00");
        set_filed(&db, &newer, "2025-01-01 00:00:00");
        let with_ann = db
            .search(
                "ordertoken prefers tea",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        let ids_on: Vec<String> = with_ann["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str().map(|s| s.to_string()))
            .collect();
        let ranks_on: Vec<Value> = with_ann["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.get("rank").cloned().unwrap_or(json!(null)))
            .collect();
        std::env::set_var("MEMPALACE_CONTRADICTION_ANNOTATION", "0");
        let off = db
            .search(
                "ordertoken prefers tea",
                10,
                0,
                None,
                None,
                None,
                None,
                None,
                "relevance",
            )
            .unwrap();
        std::env::remove_var("MEMPALACE_CONTRADICTION_ANNOTATION");
        let ids_off: Vec<String> = off["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str().map(|s| s.to_string()))
            .collect();
        let ranks_off: Vec<Value> = off["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.get("rank").cloned().unwrap_or(json!(null)))
            .collect();
        assert_eq!(ids_on, ids_off);
        assert_eq!(ranks_on, ranks_off);
    }

    // ── Phase 30 TDD tests ─────────────────────────────────────────────────────

    #[test]
    fn sort_mode_enum_exhaustive() {
        assert_eq!(SortMode::default(), SortMode::Relevance);
        assert_eq!(SortMode::parse("relevance"), SortMode::Relevance);
        assert_eq!(SortMode::parse("recency"), SortMode::Recency);
        assert_eq!(SortMode::parse("hybrid"), SortMode::Hybrid);
        assert_eq!(SortMode::parse("RECENCY"), SortMode::Recency);
        assert_eq!(SortMode::parse("unknown"), SortMode::Relevance);

        // Exhaustive match without wildcard
        for mode in [SortMode::Relevance, SortMode::Recency, SortMode::Hybrid] {
            let label = match mode {
                SortMode::Relevance => "relevance",
                SortMode::Recency => "recency",
                SortMode::Hybrid => "hybrid",
            };
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{label}\""));
            let parsed: SortMode = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, mode);
        }
    }

    #[test]
    fn search_no_default_max_distance_cutoff() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "quantum entanglement notes", None, "test", None)
            .unwrap();

        // Default SearchQuery has max_distance: None (no default cutoff per v3.12 #2792)
        let q = SearchQuery {
            query: "quantum",
            limit: 10,
            ..Default::default()
        };
        assert!(q.max_distance.is_none());
        let resp = db.search_typed(&q, None).unwrap();
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].id, id);

        // Verify distance > 1.5 is NOT dropped when max_distance is None,
        // and IS dropped when max_distance is Some(1.5).
        let make_far_hit = || RawHit {
            id: id.clone(),
            wing: "w".to_string(),
            room: "r".to_string(),
            content: "quantum entanglement notes".to_string(),
            filed_at: "2026-01-01 00:00:00".to_string(),
            source_file: None,
            score: 1.9,
            expired: false,
        };
        let mut hits_none = vec![make_far_hit()];
        retain_by_max_distance(&mut hits_none, q.max_distance);
        assert_eq!(hits_none.len(), 1, "None must disable max_distance cutoff");

        let mut hits_cutoff = vec![make_far_hit()];
        retain_by_max_distance(&mut hits_cutoff, Some(1.5));
        assert!(hits_cutoff.is_empty(), "Some(1.5) must filter distance 1.9");
    }

    #[test]
    fn search_expired_annotated_without_n_plus_1() {
        let (_dir, db) = test_db();
        let live_id = db
            .add_drawer("w", "r", "expirycheck live memo", None, "test", None)
            .unwrap();
        let dead_id = db
            .add_drawer("w", "r", "expirycheck expired memo", None, "test", None)
            .unwrap();
        db.conn
            .execute(
                "UPDATE drawers SET expires_at = datetime('now', '-1 day') WHERE id = ?1",
                params![dead_id],
            )
            .unwrap();

        // Default excludes expired
        let resp_live = db
            .search_typed(
                &SearchQuery {
                    query: "expirycheck",
                    limit: 10,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(resp_live.results.len(), 1);
        assert_eq!(resp_live.results[0].id, live_id);
        assert_eq!(resp_live.results[0].expired, None);

        // include_expired: true annotates expired in SQL without N+1
        let resp_all = db
            .search_typed(
                &SearchQuery {
                    query: "expirycheck",
                    limit: 10,
                    include_expired: true,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(resp_all.results.len(), 2);
        let dead_hit = resp_all.results.iter().find(|h| h.id == dead_id).unwrap();
        let live_hit = resp_all.results.iter().find(|h| h.id == live_id).unwrap();
        assert_eq!(dead_hit.expired, Some(true));
        assert_eq!(live_hit.expired, None);

        // Also works in recency mode
        let resp_rec = db
            .search_typed(
                &SearchQuery {
                    query: "expirycheck",
                    limit: 10,
                    sort_by: SortMode::Recency,
                    include_expired: true,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let dead_rec = resp_rec.results.iter().find(|h| h.id == dead_id).unwrap();
        assert_eq!(dead_rec.expired, Some(true));
    }

    #[test]
    fn drawers_filed_at_index_exists() {
        let (_dir, db) = test_db();
        let exists: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_drawers_filed_at'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "idx_drawers_filed_at index must exist");
    }

    #[test]
    fn update_drawer_stamps_last_modified() {
        let (_dir, db) = test_db();
        let id = db
            .add_drawer("w", "r", "initial content", None, "test", None)
            .unwrap();
        // Set old timestamp on last_modified to verify update_drawer stamps CURRENT_TIMESTAMP
        db.conn
            .execute(
                "UPDATE drawers SET last_modified = '2020-01-01 00:00:00' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        db.update_drawer(&id, "updated content", None, None, None)
            .unwrap();
        let lm: String = db
            .conn
            .query_row(
                "SELECT last_modified FROM drawers WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(
            lm, "2020-01-01 00:00:00",
            "last_modified should be stamped on update_drawer"
        );

        // Also check upsert_drawer stamps last_modified
        db.upsert_drawer(
            "upserted_1",
            "w",
            "r",
            "v1",
            None,
            "test",
            Some("2020-01-01 00:00:00"),
            None,
        )
        .unwrap();
        let lm2: String = db
            .conn
            .query_row(
                "SELECT last_modified FROM drawers WHERE id = 'upserted_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!lm2.is_empty());
        assert_ne!(
            lm2, "2020-01-01 00:00:00",
            "last_modified should be stamped on upsert_drawer"
        );

        // Also verify PalaceError::DrawerNotFound downcast on missing drawer
        let err = db
            .update_drawer("no_such_id", "x", None, None, None)
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<PalaceError>(),
            Some(PalaceError::DrawerNotFound(_))
        ));
        assert!(err.to_string().contains("DrawerNotFound"));

        let del_err = db.delete_drawer("no_such_id").unwrap_err();
        assert!(matches!(
            del_err.downcast_ref::<PalaceError>(),
            Some(PalaceError::DrawerNotFound(_))
        ));
        assert!(del_err.to_string().contains("DrawerNotFound"));
    }

    #[test]
    fn palace_meta_records_and_checks_embedder() {
        let (_dir, db) = test_db();
        // First call records embedder
        db.check_or_record_embedder("all-MiniLM-L6-v2", 384)
            .unwrap();
        // Same model + dims succeeds
        db.check_or_record_embedder("all-MiniLM-L6-v2", 384)
            .unwrap();
        // Different model fails with PalaceError::EmbedderMismatch
        let err = db
            .check_or_record_embedder("bge-small-en-v1.5", 384)
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<PalaceError>(),
            Some(PalaceError::EmbedderMismatch { .. })
        ));
        // Different dims fails with PalaceError::EmbedderMismatch
        let err2 = db
            .check_or_record_embedder("all-MiniLM-L6-v2", 768)
            .unwrap_err();
        assert!(matches!(
            err2.downcast_ref::<PalaceError>(),
            Some(PalaceError::EmbedderMismatch { .. })
        ));
    }

    #[test]
    fn sync_corroborates_directory_before_pruning() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(dir.path().join("palace").to_str().unwrap()).unwrap();

        // Corroborated directory: exists and has a readable sibling file
        let corroborated_dir = dir.path().join("project");
        std::fs::create_dir_all(&corroborated_dir).unwrap();
        std::fs::write(corroborated_dir.join("sibling.rs"), "fn ok() {}").unwrap();
        let gone_corroborated = corroborated_dir.join("deleted.rs");

        // Uncorroborated path: parent dir does not exist (simulating unmounted volume)
        let gone_unmounted = dir.path().join("unmounted_vol").join("secret.rs");

        // Uncorroborated empty directory: parent exists but has no readable regular file
        let empty_dir = dir.path().join("empty_dir");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let gone_empty = empty_dir.join("missing.rs");

        let id_corr = db
            .add_drawer(
                "w",
                "r",
                "corroborated gone",
                Some(gone_corroborated.to_str().unwrap()),
                "t",
                None,
            )
            .unwrap();
        let id_unmounted = db
            .add_drawer(
                "w",
                "r",
                "unmounted gone",
                Some(gone_unmounted.to_str().unwrap()),
                "t",
                None,
            )
            .unwrap();
        let id_empty = db
            .add_drawer(
                "w",
                "r",
                "empty dir gone",
                Some(gone_empty.to_str().unwrap()),
                "t",
                None,
            )
            .unwrap();

        let res = db.sync_sources(true, None, None).unwrap();
        assert_eq!(
            res.deleted, 1,
            "only corroborated missing file should be pruned"
        );
        assert_eq!(res.missing, 1);
        assert_eq!(
            res.unresolved.len(),
            2,
            "unmounted + empty dir files must be unresolved"
        );

        // Corroborated drawer was deleted; uncorroborated drawers were preserved
        assert!(db.get_drawer(&id_corr).is_err());
        assert!(db.get_drawer(&id_unmounted).is_ok());
        assert!(db.get_drawer(&id_empty).is_ok());
    }

    #[test]
    fn audit_log_in_sqlite_respects_palace_dir() {
        let (_d1, db1) = test_db();
        let (_d2, db2) = test_db();

        db1.log_audit(
            "add_drawer",
            &json!({"wing": "w1", "content": "top secret"}),
        );
        db1.log_audit("delete_drawer", &json!({"drawer_id": "d1"}));

        let entries1 = db1.read_audit_log(10);
        assert_eq!(entries1.len(), 2);
        // Newest first
        assert_eq!(entries1[0].operation, "delete_drawer");
        assert_eq!(entries1[1].operation, "add_drawer");
        assert!(entries1[1].params["content"]
            .as_str()
            .unwrap()
            .contains("REDACTED"));

        // Isolated per palace DB — db2 sees none of db1's audit entries
        let entries2 = db2.read_audit_log(10);
        assert!(entries2.is_empty());
    }
}
