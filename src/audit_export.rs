use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::db::Database;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warn,
    Error,
}

impl Severity {
    const fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditFinding {
    pub severity: Severity,
    pub layer: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DrawerAudit {
    pub total: usize,
    pub live: usize,
    pub expired: usize,
    pub embedded: usize,
    pub unembedded: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WingAudit {
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RoomAudit {
    pub count: usize,
    pub singleton_count: usize,
    pub singleton_ratio: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TunnelAudit {
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HallwayAudit {
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KgAudit {
    pub total: usize,
    pub active: usize,
    pub expired: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditLayers {
    pub drawers: DrawerAudit,
    pub wings: WingAudit,
    pub rooms: RoomAudit,
    pub tunnels: TunnelAudit,
    pub hallways: HallwayAudit,
    pub kg: KgAudit,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditReport {
    pub overall_score: u8,
    pub layers: AuditLayers,
    pub findings: Vec<AuditFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportSummary {
    pub files_written: usize,
    pub drawers_exported: usize,
}

struct ExportDrawer {
    id: String,
    wing: String,
    room: String,
    content: String,
    filed_at: String,
}

type GroupedDrawers = BTreeMap<(String, String), Vec<ExportDrawer>>;

#[allow(clippy::cast_precision_loss)] // Counts are well below 2^52
fn ratio(part: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 / total as f64
    }
}

fn query_count(db: &Database, sql: &str) -> Result<usize> {
    let raw: i64 = db.conn.query_row(sql, [], |r| r.get(0))?;
    Ok(usize::try_from(raw).unwrap_or(0))
}

fn query_drawers(db: &Database) -> Result<DrawerAudit> {
    let total = query_count(db, "SELECT COUNT(*) FROM drawers")?;
    let expired = query_count(
        db,
        "SELECT COUNT(*) FROM drawers WHERE expires_at IS NOT NULL AND expires_at <= datetime('now')",
    )?;
    let live = total.saturating_sub(expired);
    let embedded = query_count(
        db,
        "SELECT COUNT(*) FROM drawers d INNER JOIN vec_embedded v ON v.rowid = d.rowid",
    )?;
    let unembedded = total.saturating_sub(embedded);
    Ok(DrawerAudit {
        total,
        live,
        expired,
        embedded,
        unembedded,
    })
}

fn query_rooms(db: &Database) -> Result<RoomAudit> {
    let count = query_count(
        db,
        "SELECT COUNT(*) FROM (
             SELECT wing, room FROM drawers
             WHERE expires_at IS NULL OR expires_at > datetime('now')
             GROUP BY wing, room
         )",
    )?;
    let singleton_count = query_count(
        db,
        "SELECT COUNT(*) FROM (
             SELECT wing, room FROM drawers
             WHERE expires_at IS NULL OR expires_at > datetime('now')
             GROUP BY wing, room
             HAVING COUNT(*) <= 1
         )",
    )?;
    Ok(RoomAudit {
        count,
        singleton_count,
        singleton_ratio: ratio(singleton_count, count),
    })
}

fn query_kg(db: &Database) -> Result<KgAudit> {
    let total = query_count(db, "SELECT COUNT(*) FROM triples")?;
    let active = query_count(db, "SELECT COUNT(*) FROM triples WHERE valid_until IS NULL")?;
    let expired = total.saturating_sub(active);
    Ok(KgAudit {
        total,
        active,
        expired,
    })
}

fn push_finding(
    findings: &mut Vec<AuditFinding>,
    severity: Severity,
    layer: &'static str,
    message: String,
) {
    findings.push(AuditFinding {
        severity,
        layer,
        message,
    });
}

fn score_drawers(
    drawers: &DrawerAudit,
    vector_disabled: bool,
    score: &mut u8,
    findings: &mut Vec<AuditFinding>,
) {
    if vector_disabled {
        *score = score.saturating_sub(25);
        push_finding(
            findings,
            Severity::Error,
            "drawers",
            "Vector index is disabled due to health check divergence.".to_string(),
        );
    }
    if drawers.total == 0 {
        push_finding(
            findings,
            Severity::Info,
            "drawers",
            "Palace is empty (0 drawers).".to_string(),
        );
        return;
    }
    if drawers.live == 0 {
        *score = score.saturating_sub(30);
        push_finding(
            findings,
            Severity::Error,
            "drawers",
            format!("All {} drawer(s) are expired (0 live).", drawers.total),
        );
    }
    score_embeddings(drawers, score, findings);
    score_expiry(drawers, score, findings);
}

fn score_embeddings(drawers: &DrawerAudit, score: &mut u8, findings: &mut Vec<AuditFinding>) {
    if drawers.unembedded == 0 {
        return;
    }
    let unembedded_pct = drawers.unembedded.saturating_mul(100) / drawers.total;
    if drawers.embedded == 0 {
        *score = score.saturating_sub(25);
        push_finding(
            findings,
            Severity::Warn,
            "drawers",
            format!(
                "All {} drawer(s) lack vector embeddings; run `mempalace-mcp reindex`.",
                drawers.total
            ),
        );
    } else if unembedded_pct >= 20 {
        *score = score.saturating_sub(15);
        push_finding(
            findings,
            Severity::Warn,
            "drawers",
            format!(
                "{}/{} drawers lack vector embeddings ({unembedded_pct}%).",
                drawers.unembedded, drawers.total
            ),
        );
    } else {
        *score = score.saturating_sub(5);
        push_finding(
            findings,
            Severity::Info,
            "drawers",
            format!(
                "{}/{} drawers lack vector embeddings.",
                drawers.unembedded, drawers.total
            ),
        );
    }
}

fn score_expiry(drawers: &DrawerAudit, score: &mut u8, findings: &mut Vec<AuditFinding>) {
    if drawers.expired == 0 || drawers.live == 0 {
        return;
    }
    let expired_pct = drawers.expired.saturating_mul(100) / drawers.total;
    if expired_pct >= 25 {
        *score = score.saturating_sub(10);
        push_finding(
            findings,
            Severity::Warn,
            "drawers",
            format!(
                "{}/{} drawers are expired ({expired_pct}%); consider purging.",
                drawers.expired, drawers.total
            ),
        );
    } else {
        push_finding(
            findings,
            Severity::Info,
            "drawers",
            format!("{} expired drawer(s) present.", drawers.expired),
        );
    }
}

fn score_structure_and_kg(layers: &AuditLayers, score: &mut u8, findings: &mut Vec<AuditFinding>) {
    if layers.drawers.total == 0 {
        return;
    }
    if layers.rooms.count >= 3 && layers.rooms.singleton_ratio > 0.7 {
        *score = score.saturating_sub(10);
        push_finding(
            findings,
            Severity::Warn,
            "rooms",
            format!(
                "High singleton room ratio ({}/{}); consider consolidating.",
                layers.rooms.singleton_count, layers.rooms.count
            ),
        );
    }
    if layers.wings.count >= 2 && layers.tunnels.count == 0 {
        *score = score.saturating_sub(10);
        push_finding(
            findings,
            Severity::Info,
            "tunnels",
            format!("No cross-wing tunnels across {} wings.", layers.wings.count),
        );
    }
    if layers.rooms.count >= 3 && layers.hallways.count == 0 {
        *score = score.saturating_sub(5);
        push_finding(
            findings,
            Severity::Info,
            "hallways",
            format!("No hallways recorded across {} rooms.", layers.rooms.count),
        );
    }
    if layers.kg.total == 0 {
        *score = score.saturating_sub(10);
        push_finding(
            findings,
            Severity::Info,
            "kg",
            "Knowledge graph has no triples.".to_string(),
        );
    } else if layers.kg.expired > layers.kg.active {
        *score = score.saturating_sub(5);
        push_finding(
            findings,
            Severity::Warn,
            "kg",
            format!(
                "More expired KG triples ({}) than active ({}).",
                layers.kg.expired, layers.kg.active
            ),
        );
    }
}

/// Run a read-only health audit across all palace layers.
pub fn audit_palace(db: &Database) -> Result<AuditReport> {
    let drawers = query_drawers(db)?;
    let wings = WingAudit {
        count: query_count(
            db,
            "SELECT COUNT(DISTINCT wing) FROM drawers WHERE expires_at IS NULL OR expires_at > datetime('now')",
        )?,
    };
    let rooms = query_rooms(db)?;
    let tunnels = TunnelAudit {
        count: query_count(db, "SELECT COUNT(*) FROM tunnels")?,
    };
    let hallways = HallwayAudit {
        count: query_count(db, "SELECT COUNT(*) FROM hallways")?,
    };
    let kg = query_kg(db)?;

    let layers = AuditLayers {
        drawers,
        wings,
        rooms,
        tunnels,
        hallways,
        kg,
    };

    let mut score: u8 = 100;
    let mut findings = Vec::new();
    score_drawers(
        &layers.drawers,
        db.vector_disabled,
        &mut score,
        &mut findings,
    );
    score_structure_and_kg(&layers, &mut score, &mut findings);

    Ok(AuditReport {
        overall_score: score,
        layers,
        findings,
    })
}

/// Format an `AuditReport` for human-readable terminal output.
pub fn format_audit_text(report: &AuditReport) -> String {
    let mut out = String::new();
    let l = &report.layers;
    let singleton_pct = l.rooms.singleton_ratio * 100.0;
    let _ = writeln!(out, "MemPalace Audit — Score: {}/100", report.overall_score);
    let _ = writeln!(
        out,
        "  Drawers:  {} total ({} live, {} expired, {} embedded, {} unembedded)",
        l.drawers.total,
        l.drawers.live,
        l.drawers.expired,
        l.drawers.embedded,
        l.drawers.unembedded
    );
    let _ = writeln!(out, "  Wings:    {}", l.wings.count);
    let _ = writeln!(
        out,
        "  Rooms:    {} ({} singleton, {singleton_pct:.0}%)",
        l.rooms.count, l.rooms.singleton_count
    );
    let _ = writeln!(out, "  Tunnels:  {}", l.tunnels.count);
    let _ = writeln!(out, "  Hallways: {}", l.hallways.count);
    let _ = writeln!(
        out,
        "  KG:       {} triples ({} active, {} expired)",
        l.kg.total, l.kg.active, l.kg.expired
    );
    if !report.findings.is_empty() {
        let _ = writeln!(out, "Findings:");
        for f in &report.findings {
            let _ = writeln!(
                out,
                "  [{}] ({}) {}",
                f.severity.label(),
                f.layer,
                f.message
            );
        }
    }
    out
}

/// Sanitize a single path component against directory traversal and separators.
fn sanitize_path_component(raw: &str) -> String {
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed.to_string()
    }
}

fn load_live_drawers(db: &Database) -> Result<Vec<ExportDrawer>> {
    let mut stmt = db.conn.prepare(
        "SELECT id, wing, room, content, COALESCE(filed_at, '')
         FROM drawers
         WHERE expires_at IS NULL OR expires_at > datetime('now')
         ORDER BY wing ASC, room ASC, filed_at ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(ExportDrawer {
            id: r.get(0)?,
            wing: r.get(1)?,
            room: r.get(2)?,
            content: r.get(3)?,
            filed_at: r.get(4)?,
        })
    })?;
    let mut drawers = Vec::new();
    for row in rows {
        drawers.push(row?);
    }
    Ok(drawers)
}

fn render_room_markdown(drawers: &[ExportDrawer]) -> String {
    let mut md = String::new();
    let mut current_header: Option<(&str, &str)> = None;
    for drawer in drawers {
        let pair = (drawer.wing.as_str(), drawer.room.as_str());
        if current_header != Some(pair) {
            if current_header.is_some() {
                let _ = writeln!(md);
            }
            let _ = writeln!(md, "# {} / {}", drawer.wing, drawer.room);
            current_header = Some(pair);
        }
        let _ = writeln!(md);
        let _ = writeln!(md, "## {} ({})", drawer.id, drawer.filed_at);
        let _ = writeln!(md);
        let _ = writeln!(md, "{}", drawer.content);
    }
    md
}

/// Export all non-expired drawers grouped by `(wing, room)` to Markdown files.
pub fn export_markdown(db: &Database, out_dir: &Path) -> Result<ExportSummary> {
    let drawers = load_live_drawers(db)?;
    let mut grouped: GroupedDrawers = BTreeMap::new();
    for drawer in drawers {
        let safe_wing = sanitize_path_component(&drawer.wing);
        let safe_room = sanitize_path_component(&drawer.room);
        grouped
            .entry((safe_wing, safe_room))
            .or_default()
            .push(drawer);
    }

    std::fs::create_dir_all(out_dir)?;
    let mut files_written = 0usize;
    let mut drawers_exported = 0usize;

    for ((safe_wing, safe_room), group) in grouped {
        let wing_dir = out_dir.join(&safe_wing);
        std::fs::create_dir_all(&wing_dir)?;
        let file_path = wing_dir.join(format!("{safe_room}.md"));
        let markdown = render_room_markdown(&group);
        std::fs::write(&file_path, markdown)?;
        files_written += 1;
        drawers_exported += group.len();
    }

    Ok(ExportSummary {
        files_written,
        drawers_exported,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_temp_db() -> (tempfile::TempDir, Database) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open(dir.path().to_str().unwrap()).unwrap();
        (dir, db)
    }

    #[test]
    fn audit_scores_palace_layers_and_json() {
        let (_dir, db) = open_temp_db();

        db.add_drawer_ex(
            "eng",
            "rust",
            "Ownership and borrowing notes.",
            None,
            "test",
            None,
            None,
        )
        .unwrap();
        db.add_drawer_ex(
            "eng",
            "rust",
            "Second note in eng/rust so it is not singleton.",
            None,
            "test",
            None,
            None,
        )
        .unwrap();
        db.add_drawer_ex(
            "ops",
            "deploy",
            "Deployment checklist.",
            None,
            "test",
            None,
            None,
        )
        .unwrap();
        db.add_drawer_ex(
            "ops",
            "stale",
            "Expired temporary note.",
            None,
            "test",
            None,
            Some("2000-01-01 00:00:00"),
        )
        .unwrap();

        let first_rowid: i64 = db
            .conn
            .query_row("SELECT rowid FROM drawers LIMIT 1", [], |r| r.get(0))
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO vec_embedded (rowid) VALUES (?1)",
                rusqlite::params![first_rowid],
            )
            .unwrap();

        db.conn
            .execute(
                "INSERT INTO tunnels (id, source_wing, source_room, target_wing, target_room, label)
                 VALUES ('t1', 'eng', 'rust', 'ops', 'deploy', 'builds')",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO hallways (id, wing, entity_a, entity_b, co_occurrence_count)
                 VALUES ('h1', 'eng', 'cargo', 'clippy', 2)",
                [],
            )
            .unwrap();

        db.conn
            .execute(
                "INSERT INTO triples (id, subject, predicate, object, valid_from, valid_until)
                 VALUES ('k1', 'mempalace', 'written_in', 'rust', NULL, NULL)",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO triples (id, subject, predicate, object, valid_from, valid_until)
                 VALUES ('k2', 'mempalace', 'used', 'chromadb', '2025-01-01', '2025-06-01')",
                [],
            )
            .unwrap();

        let report = audit_palace(&db).unwrap();
        assert!(report.overall_score <= 100);
        assert_eq!(report.layers.drawers.total, 4);
        assert_eq!(report.layers.drawers.live, 3);
        assert_eq!(report.layers.drawers.expired, 1);
        assert_eq!(report.layers.drawers.embedded, 1);
        assert_eq!(report.layers.drawers.unembedded, 3);
        assert_eq!(report.layers.wings.count, 2);
        assert_eq!(report.layers.rooms.count, 2);
        assert_eq!(report.layers.rooms.singleton_count, 1);
        assert!((report.layers.rooms.singleton_ratio - 0.5).abs() < 1e-9);
        assert_eq!(report.layers.tunnels.count, 1);
        assert_eq!(report.layers.hallways.count, 1);
        assert_eq!(report.layers.kg.total, 2);
        assert_eq!(report.layers.kg.active, 1);
        assert_eq!(report.layers.kg.expired, 1);
        assert!(!report.findings.is_empty());

        let text = format_audit_text(&report);
        assert!(text.contains(&format!("{}/100", report.overall_score)));
        assert!(text.contains("Drawers:"));
        assert!(text.contains("KG:"));

        let json_str = serde_json::to_string_pretty(&report).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["overall_score"], report.overall_score);
        assert_eq!(parsed["layers"]["drawers"]["total"], 4);
        assert_eq!(parsed["layers"]["kg"]["active"], 1);
        assert!(parsed["findings"].is_array());
    }

    #[test]
    fn export_markdown_writes_wing_room_files() {
        let (_dir, db) = open_temp_db();
        let out_dir = tempfile::TempDir::new().unwrap();

        let id1 = db
            .add_drawer_ex(
                "eng",
                "rust",
                "Verbatim content with `code` and\nmultiline text.",
                None,
                "test",
                None,
                None,
            )
            .unwrap();
        let id2 = db
            .add_drawer_ex(
                "eng",
                "rust",
                "Second entry in the same room.",
                None,
                "test",
                None,
                None,
            )
            .unwrap();
        let id3 = db
            .add_drawer_ex(
                "../../evil/wing",
                "..\\secret\\room",
                "Sanitized path content.",
                None,
                "test",
                None,
                None,
            )
            .unwrap();
        db.add_drawer_ex(
            "eng",
            "expired-room",
            "Should not appear in export.",
            None,
            "test",
            None,
            Some("2000-01-01 00:00:00"),
        )
        .unwrap();

        let summary = export_markdown(&db, out_dir.path()).unwrap();
        assert_eq!(summary.files_written, 2);
        assert_eq!(summary.drawers_exported, 3);

        let rust_md = std::fs::read_to_string(out_dir.path().join("eng").join("rust.md")).unwrap();
        assert!(rust_md.starts_with("# eng / rust\n"));
        assert!(rust_md.contains(&format!("## {id1} (")));
        assert!(rust_md.contains("Verbatim content with `code` and\nmultiline text."));
        assert!(rust_md.contains(&format!("## {id2} (")));
        assert!(rust_md.contains("Second entry in the same room."));

        assert!(!out_dir.path().join("eng").join("expired-room.md").exists());

        let mut found_sanitized = false;
        for entry in walkdir::WalkDir::new(out_dir.path())
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
        {
            assert!(entry.path().starts_with(out_dir.path()));
            let body = std::fs::read_to_string(entry.path()).unwrap();
            if body.contains(&id3) {
                assert!(body.contains("Sanitized path content."));
                found_sanitized = true;
            }
        }
        assert!(
            found_sanitized,
            "sanitized drawer must be exported inside out_dir"
        );
    }
}
