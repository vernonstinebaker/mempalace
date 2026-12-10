use anyhow::Result;
use rusqlite::{params, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::db::Database;

const TRIPLE_COLUMNS: &str = "subject, predicate, object, valid_from, valid_until, source_closet, source_file, source_drawer_id";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Outgoing,
    Incoming,
    #[default]
    Both,
}

impl Direction {
    const fn entity_predicate(self) -> &'static str {
        match self {
            Self::Outgoing => "subject = ?1",
            Self::Incoming => "object = ?1",
            Self::Both => "(subject = ?1 OR object = ?1)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Triple {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_closet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_drawer_id: Option<String>,
}

impl Triple {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            subject: row.get(0)?,
            predicate: row.get(1)?,
            object: row.get(2)?,
            valid_from: row.get(3)?,
            valid_until: row.get(4)?,
            source_closet: row.get(5)?,
            source_file: row.get(6)?,
            source_drawer_id: row.get(7)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KgQueryResult {
    pub facts: Vec<Triple>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KgTimelineResult {
    pub facts: Vec<Triple>,
    pub total: usize,
    pub limit: Option<usize>,
    pub offset: usize,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KgStats {
    pub unique_entities: i64,
    pub total_triples: i64,
    pub current_facts: i64,
    pub expired_facts: i64,
    pub relationship_types: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SupersedeResult {
    pub success: bool,
    pub triple_id: String,
    pub fact: String,
    pub superseded: String,
    pub at: String,
}

#[derive(Debug, Clone, Copy)]
pub struct AddTripleRequest<'a> {
    pub subject: &'a str,
    pub predicate: &'a str,
    pub object: &'a str,
    pub valid_from: Option<&'a str>,
    pub valid_to: Option<&'a str>,
    pub source_closet: Option<&'a str>,
}

#[derive(Debug, Clone, Copy)]
pub struct SupersedeRequest<'a> {
    pub subject: &'a str,
    pub predicate: &'a str,
    pub old_object: &'a str,
    pub new_object: &'a str,
    pub at: Option<&'a str>,
}

pub struct KnowledgeGraph<'a> {
    pub db: &'a Database,
}

impl<'a> KnowledgeGraph<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn query_entity_typed(
        &self,
        entity: &str,
        as_of: Option<&str>,
        direction: Direction,
    ) -> Result<KgQueryResult> {
        let pred = direction.entity_predicate();
        let sql = format!(
            "SELECT {TRIPLE_COLUMNS} FROM triples WHERE {pred} \
             AND (?2 IS NULL OR (valid_from IS NULL OR valid_from <= ?2) \
                 AND (valid_until IS NULL OR valid_until > ?2))"
        );
        let mut stmt = self.db.conn.prepare(&sql)?;
        let facts = stmt
            .query_map(params![entity, as_of], Triple::from_row)
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();
        Ok(KgQueryResult { facts })
    }

    fn find_existing_triple(&self, req: AddTripleRequest<'_>) -> Result<Option<String>> {
        if req.valid_to.is_some() {
            return Ok(self
                .db
                .conn
                .query_row(
                    "SELECT id FROM triples \
                     WHERE subject = ?1 AND predicate = ?2 AND object = ?3 \
                     AND valid_from IS ?4 AND valid_until IS ?5",
                    params![
                        req.subject,
                        req.predicate,
                        req.object,
                        req.valid_from,
                        req.valid_to
                    ],
                    |r| r.get(0),
                )
                .optional()?);
        }
        Ok(self
            .db
            .conn
            .query_row(
                "SELECT id FROM triples \
                 WHERE subject = ?1 AND predicate = ?2 AND object = ?3 \
                 AND valid_until IS NULL",
                params![req.subject, req.predicate, req.object],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn add_triple_typed(&self, req: AddTripleRequest<'_>) -> Result<String> {
        if let (Some(vf), Some(vt)) = (req.valid_from, req.valid_to) {
            if vt < vf {
                return Err(anyhow::anyhow!(
                    "Invalid date range: valid_to ({vt}) precedes valid_from ({vf})"
                ));
            }
        }
        if let Some(id) = self.find_existing_triple(req)? {
            return Ok(id);
        }

        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let hash_input = format!(
            "{}|{}|{}|{:?}|{:?}|{now_ns}",
            req.subject, req.predicate, req.object, req.valid_from, req.valid_to
        );
        let digest = md5::compute(hash_input.as_bytes());
        let hex = format!("{digest:x}");
        let triple_id = format!("triple_{}", &hex[..16]);

        self.db.conn.execute(
            "INSERT INTO triples (id, subject, predicate, object, valid_from, valid_until, source_closet, source_file, source_drawer_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                triple_id,
                req.subject,
                req.predicate,
                req.object,
                req.valid_from,
                req.valid_to,
                req.source_closet,
                Option::<&str>::None,
                Option::<&str>::None
            ],
        )?;

        Ok(triple_id)
    }

    fn supersede_in_tx(&self, req: SupersedeRequest<'_>, at: &str) -> Result<SupersedeResult> {
        let open: Option<String> = self
            .db
            .conn
            .query_row(
                "SELECT id FROM triples \
                 WHERE subject = ?1 AND predicate = ?2 AND object = ?3 AND valid_until IS NULL",
                params![req.subject, req.predicate, req.old_object],
                |r| r.get(0),
            )
            .optional()?;
        let Some(old_id) = open else {
            let ended: Option<String> = self
                .db
                .conn
                .query_row(
                    "SELECT id FROM triples WHERE subject = ?1 AND predicate = ?2 AND object = ?3",
                    params![req.subject, req.predicate, req.old_object],
                    |r| r.get(0),
                )
                .optional()?;
            if ended.is_some() {
                return Err(anyhow::anyhow!("FactAlreadyEnded"));
            }
            return Err(anyhow::anyhow!("FactNotFound"));
        };

        self.db.conn.execute(
            "UPDATE triples SET valid_until = ?1 WHERE id = ?2",
            params![at, &old_id],
        )?;

        let new_id = self.add_triple_typed(AddTripleRequest {
            subject: req.subject,
            predicate: req.predicate,
            object: req.new_object,
            valid_from: Some(at),
            valid_to: None,
            source_closet: None,
        })?;

        Ok(SupersedeResult {
            success: true,
            triple_id: new_id,
            fact: format!("{} → {} → {}", req.subject, req.predicate, req.new_object),
            superseded: old_id,
            at: at.to_string(),
        })
    }

    pub fn supersede_typed(&self, req: SupersedeRequest<'_>) -> Result<SupersedeResult> {
        if req.old_object == req.new_object {
            return Err(anyhow::anyhow!(
                "InvalidArgument: old_object and new_object must differ"
            ));
        }
        let at =
            match req.at {
                Some(s) => s.to_string(),
                None => self.db.conn.query_row(
                    "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
                    [],
                    |r| r.get::<_, String>(0),
                )?,
            };

        self.db.conn.execute("BEGIN IMMEDIATE", [])?;
        let result = self.supersede_in_tx(req, &at);
        match &result {
            Ok(_) => {
                self.db.conn.execute("COMMIT", [])?;
            }
            Err(_) => {
                let _ = self.db.conn.execute("ROLLBACK", []);
            }
        }
        result
    }

    pub fn set_triple_provenance(
        &self,
        triple_id: &str,
        source_file: Option<&str>,
        source_drawer_id: Option<&str>,
    ) -> Result<()> {
        self.db.conn.execute(
            "UPDATE triples SET source_file=?2, source_drawer_id=?3 WHERE id=?1",
            params![triple_id, source_file, source_drawer_id],
        )?;
        Ok(())
    }

    pub fn invalidate(
        &self,
        subject: &str,
        predicate: &str,
        object: &str,
        ended: Option<&str>,
    ) -> Result<()> {
        self.db.conn.execute(
            "UPDATE triples SET valid_until = COALESCE(?4, date('now'))
             WHERE subject = ?1 AND predicate = ?2 AND object = ?3
             AND valid_until IS NULL",
            params![subject, predicate, object, ended],
        )?;
        Ok(())
    }

    pub fn get_timeline_paged(
        &self,
        entity: Option<&str>,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<KgTimelineResult> {
        let limit_sql = limit.map_or(-1_i64, |l| i64::try_from(l).unwrap_or(i64::MAX));
        let offset_sql = i64::try_from(offset).unwrap_or(i64::MAX);

        let total_i64: i64 = self.db.conn.query_row(
            "SELECT COUNT(*) FROM triples WHERE (?1 IS NULL OR subject = ?1 OR object = ?1)",
            params![entity],
            |r| r.get(0),
        )?;
        let sql = format!(
            "SELECT {TRIPLE_COLUMNS} FROM triples \
             WHERE (?1 IS NULL OR subject = ?1 OR object = ?1) \
             ORDER BY COALESCE(valid_from, '0000-00-00') LIMIT ?2 OFFSET ?3"
        );
        let mut stmt = self.db.conn.prepare(&sql)?;
        let facts: Vec<Triple> = stmt
            .query_map(params![entity, limit_sql, offset_sql], Triple::from_row)
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        let total = usize::try_from(total_i64).unwrap_or(0);
        let has_more = offset.saturating_add(facts.len()) < total;
        Ok(KgTimelineResult {
            facts,
            total,
            limit,
            offset,
            has_more,
        })
    }

    pub fn get_stats_typed(&self) -> Result<KgStats> {
        let unique_entities: i64 = self.db.conn.query_row(
            "SELECT COUNT(*) FROM (SELECT subject AS e FROM triples UNION SELECT object FROM triples)",
            [],
            |r| r.get(0),
        )?;
        let total_triples: i64 =
            self.db
                .conn
                .query_row("SELECT COUNT(*) FROM triples", [], |r| r.get(0))?;
        let current_facts: i64 = self.db.conn.query_row(
            "SELECT COUNT(*) FROM triples WHERE valid_until IS NULL",
            [],
            |r| r.get(0),
        )?;
        let expired_facts = total_triples - current_facts;

        let mut stmt = self
            .db
            .conn
            .prepare("SELECT DISTINCT predicate FROM triples ORDER BY predicate")?;
        let relationship_types: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default();

        Ok(KgStats {
            unique_entities,
            total_triples,
            current_facts,
            expired_facts,
            relationship_types,
        })
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use tempfile::TempDir;

    fn test_db() -> (TempDir, Database) {
        let dir = TempDir::new().unwrap();
        let db = Database::open(dir.path().to_str().unwrap()).unwrap();
        (dir, db)
    }

    fn triple<'a>(subject: &'a str, predicate: &'a str, object: &'a str) -> AddTripleRequest<'a> {
        AddTripleRequest {
            subject,
            predicate,
            object,
            valid_from: None,
            valid_to: None,
            source_closet: None,
        }
    }

    #[test]
    fn test_add_triple() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        let id = kg
            .add_triple_typed(triple("Alice", "loves", "chess"))
            .unwrap();
        assert!(id.starts_with("triple_"));
        // Verify in DB
        let (s, p, o): (String, String, String) = db
            .conn
            .query_row(
                "SELECT subject, predicate, object FROM triples WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(s, "Alice");
        assert_eq!(p, "loves");
        assert_eq!(o, "chess");
    }

    #[test]
    fn test_add_triple_idempotent() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        let id1 = kg
            .add_triple_typed(triple("Alice", "loves", "chess"))
            .unwrap();
        let id2 = kg
            .add_triple_typed(triple("Alice", "loves", "chess"))
            .unwrap();
        assert_eq!(id1, id2); // Same active triple returns same ID
    }

    #[test]
    fn test_add_triple_with_valid_from() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        let id = kg
            .add_triple_typed(AddTripleRequest {
                valid_from: Some("2026-09-01"),
                ..triple("Max", "started_school", "Year 7")
            })
            .unwrap();
        let vf: String = db
            .conn
            .query_row(
                "SELECT valid_from FROM triples WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vf, "2026-09-01");
    }

    #[test]
    fn test_add_triple_with_source_closet() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        let id = kg
            .add_triple_typed(AddTripleRequest {
                source_closet: Some("closet_42"),
                ..triple("X", "relates_to", "Y")
            })
            .unwrap();
        let sc: String = db
            .conn
            .query_row(
                "SELECT source_closet FROM triples WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sc, "closet_42");
    }

    #[test]
    fn test_query_entity_outgoing() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("Alice", "child_of", "Bob"))
            .unwrap();
        kg.add_triple_typed(triple("Bob", "child_of", "Charlie"))
            .unwrap();
        let res = kg
            .query_entity_typed("Alice", None, Direction::Outgoing)
            .unwrap();
        assert_eq!(res.facts.len(), 1);
        assert_eq!(res.facts[0].subject, "Alice");
        assert_eq!(res.facts[0].predicate, "child_of");
        assert_eq!(res.facts[0].object, "Bob");
    }

    #[test]
    fn test_query_entity_incoming() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("Alice", "child_of", "Bob"))
            .unwrap();
        let res = kg
            .query_entity_typed("Bob", None, Direction::Incoming)
            .unwrap();
        assert_eq!(res.facts.len(), 1);
        assert_eq!(res.facts[0].subject, "Alice");
    }

    #[test]
    fn test_query_entity_both() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("Alice", "child_of", "Bob"))
            .unwrap();
        kg.add_triple_typed(triple("Bob", "child_of", "Charlie"))
            .unwrap();
        let res = kg.query_entity_typed("Bob", None, Direction::Both).unwrap();
        assert_eq!(res.facts.len(), 2);
    }

    #[test]
    fn test_query_as_of() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2020-01-01"),
            ..triple("Alice", "works_at", "ACME")
        })
        .unwrap();
        // Should be valid at 2021-01-01
        let res = kg
            .query_entity_typed("Alice", Some("2021-01-01"), Direction::Both)
            .unwrap();
        assert_eq!(res.facts.len(), 1);
        // Should NOT match before valid_from
        let res = kg
            .query_entity_typed("Alice", Some("2019-01-01"), Direction::Both)
            .unwrap();
        assert_eq!(res.facts.len(), 0);
    }

    #[test]
    fn test_invalidate() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2020-01-01"),
            ..triple("Alice", "works_at", "ACME")
        })
        .unwrap();
        kg.invalidate("Alice", "works_at", "ACME", Some("2024-01-01"))
            .unwrap();
        let vu: String = db
            .conn
            .query_row(
                "SELECT valid_until FROM triples WHERE subject='Alice' AND predicate='works_at'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vu, "2024-01-01");
    }

    #[test]
    fn test_invalidate_defaults_to_today() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("Alice", "works_at", "ACME"))
            .unwrap();
        kg.invalidate("Alice", "works_at", "ACME", None).unwrap();
        let vu: Option<String> = db
            .conn
            .query_row(
                "SELECT valid_until FROM triples WHERE subject='Alice'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(vu.is_some());
    }

    #[test]
    fn test_timeline_entity() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("1990-01-01"),
            ..triple("Alice", "born", "1990")
        })
        .unwrap();
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2012-06-01"),
            ..triple("Alice", "graduated", "2012")
        })
        .unwrap();
        let timeline = kg.get_timeline_paged(Some("Alice"), None, 0).unwrap();
        assert_eq!(timeline.facts.len(), 2);
        // Should be ordered by valid_from
        assert_eq!(timeline.facts[0].valid_from.as_deref(), Some("1990-01-01"));
        assert_eq!(timeline.facts[1].valid_from.as_deref(), Some("2012-06-01"));
    }

    #[test]
    fn test_stats_with_expired_facts() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("A", "p", "B")).unwrap();
        kg.invalidate("A", "p", "B", Some("2025-01-01")).unwrap();
        let stats = kg.get_stats_typed().unwrap();
        assert_eq!(stats.total_triples, 1);
        assert_eq!(stats.current_facts, 0);
        assert_eq!(stats.expired_facts, 1);
    }

    #[test]
    fn test_add_triple_with_valid_to() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        let id = kg
            .add_triple_typed(AddTripleRequest {
                valid_from: Some("2020-01-01"),
                valid_to: Some("2023-12-31"),
                ..triple("Alice", "worked_at", "ACME")
            })
            .unwrap();
        // Verify valid_until is set
        let vu: Option<String> = db
            .conn
            .query_row(
                "SELECT valid_until FROM triples WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vu.unwrap(), "2023-12-31");
    }

    #[test]
    fn test_add_triple_rejects_inverted_interval() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        let result = kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2024-12-31"),
            valid_to: Some("2020-01-01"),
            ..triple("X", "p", "Y")
        });
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("precedes"));
    }

    #[test]
    fn test_stats() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("Alice", "loves", "chess"))
            .unwrap();
        kg.add_triple_typed(triple("Bob", "loves", "go")).unwrap();
        let stats = kg.get_stats_typed().unwrap();
        assert_eq!(stats.total_triples, 2);
        assert_eq!(stats.current_facts, 2);
        assert_eq!(stats.expired_facts, 0);
        // unique_entities: Alice, chess, Bob, go = 4
        assert_eq!(stats.unique_entities, 4);
        // relationship_types: ["loves"]
        assert_eq!(stats.relationship_types, vec!["loves"]);
    }

    #[test]
    fn test_query_as_of_excludes_valid_until_instant() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2020-01-01"),
            valid_to: Some("2024-01-01"),
            ..triple("Alice", "works_at", "ACME")
        })
        .unwrap();
        let before = kg
            .query_entity_typed("Alice", Some("2023-12-31"), Direction::Both)
            .unwrap();
        assert_eq!(before.facts.len(), 1);
        let at_end = kg
            .query_entity_typed("Alice", Some("2024-01-01"), Direction::Both)
            .unwrap();
        assert_eq!(at_end.facts.len(), 0);
    }

    #[test]
    fn test_supersede_closes_old_opens_new() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("Alice", "lives_in", "Boston"))
            .unwrap();
        let result = kg
            .supersede_typed(SupersedeRequest {
                subject: "Alice",
                predicate: "lives_in",
                old_object: "Boston",
                new_object: "Austin",
                at: Some("2026-03-01"),
            })
            .unwrap();
        assert!(result.success);
        assert_eq!(result.at, "2026-03-01");
        let old_until: String = db
            .conn
            .query_row(
                "SELECT valid_until FROM triples WHERE object='Boston'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_until, "2026-03-01");
        let new_from: String = db
            .conn
            .query_row(
                "SELECT valid_from FROM triples WHERE object='Austin'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new_from, "2026-03-01");
        let at_boundary = kg
            .query_entity_typed("Alice", Some("2026-03-01"), Direction::Outgoing)
            .unwrap();
        assert_eq!(at_boundary.facts.len(), 1);
        assert_eq!(at_boundary.facts[0].object, "Austin");
    }

    #[test]
    fn test_supersede_missing_old_errors() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        let err = kg
            .supersede_typed(SupersedeRequest {
                subject: "Alice",
                predicate: "lives_in",
                old_object: "Boston",
                new_object: "Austin",
                at: None,
            })
            .unwrap_err();
        assert!(err.to_string().contains("FactNotFound"));
    }

    #[test]
    fn test_supersede_already_ended_errors() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("Alice", "lives_in", "Boston"))
            .unwrap();
        kg.invalidate("Alice", "lives_in", "Boston", Some("2025-01-01"))
            .unwrap();
        let err = kg
            .supersede_typed(SupersedeRequest {
                subject: "Alice",
                predicate: "lives_in",
                old_object: "Boston",
                new_object: "Austin",
                at: None,
            })
            .unwrap_err();
        assert!(err.to_string().contains("FactAlreadyEnded"));
    }

    #[test]
    fn test_add_triple_stores_source_file() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        let id = kg.add_triple_typed(triple("A", "p", "B")).unwrap();
        kg.set_triple_provenance(&id, Some("/notes.md"), Some("drawer_1"))
            .unwrap();
        let (sf, sd): (String, String) = db
            .conn
            .query_row(
                "SELECT source_file, source_drawer_id FROM triples WHERE id=?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(sf, "/notes.md");
        assert_eq!(sd, "drawer_1");
    }

    #[test]
    fn test_supersede_same_object_rejected() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("Alice", "lives_in", "Boston"))
            .unwrap();
        let err = kg
            .supersede_typed(SupersedeRequest {
                subject: "Alice",
                predicate: "lives_in",
                old_object: "Boston",
                new_object: "Boston",
                at: None,
            })
            .unwrap_err();
        assert!(err.to_string().contains("must differ"));
    }

    #[test]
    fn test_query_as_of_at_boundary_returns_only_successor() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2020-01-01"),
            valid_to: Some("2026-06-01"),
            ..triple("Alice", "lives_in", "Boston")
        })
        .unwrap();
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2026-06-01"),
            ..triple("Alice", "lives_in", "Austin")
        })
        .unwrap();
        let res = kg
            .query_entity_typed("Alice", Some("2026-06-01"), Direction::Outgoing)
            .unwrap();
        assert_eq!(res.facts.len(), 1);
        assert_eq!(res.facts[0].object, "Austin");
    }

    #[test]
    fn test_query_as_of_day_before_returns_predecessor() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2020-01-01"),
            valid_to: Some("2026-06-01"),
            ..triple("Alice", "lives_in", "Boston")
        })
        .unwrap();
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2026-06-01"),
            ..triple("Alice", "lives_in", "Austin")
        })
        .unwrap();
        let res = kg
            .query_entity_typed("Alice", Some("2026-05-31"), Direction::Outgoing)
            .unwrap();
        assert_eq!(res.facts.len(), 1);
        assert_eq!(res.facts[0].object, "Boston");
    }

    #[test]
    fn direction_enum_parses_and_queries() {
        assert_eq!(
            serde_json::from_str::<Direction>("\"outgoing\"").unwrap(),
            Direction::Outgoing
        );
        assert_eq!(
            serde_json::from_str::<Direction>("\"incoming\"").unwrap(),
            Direction::Incoming
        );
        assert_eq!(
            serde_json::from_str::<Direction>("\"both\"").unwrap(),
            Direction::Both
        );
        assert!(serde_json::from_str::<Direction>("\"anything_else\"").is_err());

        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(triple("Alice", "knows", "Bob"))
            .unwrap();
        kg.add_triple_typed(triple("Bob", "knows", "Charlie"))
            .unwrap();

        let out = kg
            .query_entity_typed("Bob", None, Direction::Outgoing)
            .unwrap();
        assert_eq!(out.facts.len(), 1);
        assert_eq!(out.facts[0].object, "Charlie");

        let inc = kg
            .query_entity_typed("Bob", None, Direction::Incoming)
            .unwrap();
        assert_eq!(inc.facts.len(), 1);
        assert_eq!(inc.facts[0].subject, "Alice");

        let both = kg.query_entity_typed("Bob", None, Direction::Both).unwrap();
        assert_eq!(both.facts.len(), 2);
    }

    #[test]
    fn kg_timeline_paginates_limit_offset() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        for (i, year) in ["2020", "2021", "2022", "2023", "2024"].iter().enumerate() {
            let obj = format!("m{i}");
            let vf = format!("{year}-01-01");
            kg.add_triple_typed(AddTripleRequest {
                valid_from: Some(&vf),
                ..triple("Alice", "milestone", &obj)
            })
            .unwrap();
        }
        kg.add_triple_typed(AddTripleRequest {
            valid_from: Some("2025-01-01"),
            ..triple("Bob", "milestone", "b0")
        })
        .unwrap();

        let p1 = kg.get_timeline_paged(Some("Alice"), Some(2), 0).unwrap();
        assert_eq!(p1.facts.len(), 2);
        assert_eq!(p1.total, 5);
        assert_eq!(p1.limit, Some(2));
        assert_eq!(p1.offset, 0);
        assert!(p1.has_more);
        assert_eq!(p1.facts[0].valid_from.as_deref(), Some("2020-01-01"));
        assert_eq!(p1.facts[1].valid_from.as_deref(), Some("2021-01-01"));

        let p2 = kg.get_timeline_paged(Some("Alice"), Some(2), 2).unwrap();
        assert_eq!(p2.facts.len(), 2);
        assert!(p2.has_more);
        assert_eq!(p2.facts[0].valid_from.as_deref(), Some("2022-01-01"));

        let p3 = kg.get_timeline_paged(Some("Alice"), Some(2), 4).unwrap();
        assert_eq!(p3.facts.len(), 1);
        assert!(!p3.has_more);
        assert_eq!(p3.facts[0].valid_from.as_deref(), Some("2024-01-01"));

        let all_page = kg.get_timeline_paged(None, Some(3), 0).unwrap();
        assert_eq!(all_page.facts.len(), 3);
        assert_eq!(all_page.total, 6);
        assert!(all_page.has_more);
    }

    #[test]
    fn kg_add_triple_dedupes_identical_closed_interval() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);

        let id1 = kg
            .add_triple_typed(AddTripleRequest {
                valid_from: Some("2020-01-01"),
                valid_to: Some("2023-12-31"),
                ..triple("Alice", "worked_at", "ACME")
            })
            .unwrap();
        let id2 = kg
            .add_triple_typed(AddTripleRequest {
                valid_from: Some("2020-01-01"),
                valid_to: Some("2023-12-31"),
                ..triple("Alice", "worked_at", "ACME")
            })
            .unwrap();
        assert_eq!(id1, id2);

        let id3 = kg
            .add_triple_typed(AddTripleRequest {
                valid_from: Some("2024-01-01"),
                valid_to: Some("2025-12-31"),
                ..triple("Alice", "worked_at", "ACME")
            })
            .unwrap();
        assert_ne!(id1, id3);

        let id4 = kg
            .add_triple_typed(AddTripleRequest {
                valid_to: Some("2019-12-31"),
                ..triple("Alice", "worked_at", "ACME")
            })
            .unwrap();
        let id5 = kg
            .add_triple_typed(AddTripleRequest {
                valid_to: Some("2019-12-31"),
                ..triple("Alice", "worked_at", "ACME")
            })
            .unwrap();
        assert_eq!(id4, id5);

        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM triples", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }
}
