//! Derived profile and one-call session context. Pure composition over
//! existing KG triples, FTS search, recent drawers, and diary entries.

use anyhow::Result;
use rusqlite::params;
use serde::Serialize;

use crate::db::{Database, DiaryEntry, RecentDrawer, SearchQuery, SortMode};

#[derive(Debug, Clone, Serialize)]
pub struct StaticFact {
    pub predicate: String,
    pub object: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DynamicHit {
    pub id: String,
    pub wing: String,
    pub room: String,
    pub filed_at: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileResult {
    pub success: bool,
    pub entity: String,
    #[serde(rename = "static")]
    pub static_facts: Vec<StaticFact>,
    pub dynamic: Vec<DynamicHit>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContextResult {
    pub success: bool,
    pub profile: ProfileResult,
    pub recent_drawers: Vec<RecentDrawer>,
    pub diary_tail: Vec<DiaryEntry>,
}

pub fn profile_typed(db: &Database, entity: &str, dynamic_limit: usize) -> Result<ProfileResult> {
    let dynamic_limit = dynamic_limit.clamp(1, 50);
    let static_facts = static_profile(db, entity)?;
    let dynamic = dynamic_profile(db, entity, dynamic_limit)?;
    Ok(ProfileResult {
        success: true,
        entity: entity.to_string(),
        static_facts,
        dynamic,
    })
}

pub fn context_typed(
    db: &Database,
    entity: &str,
    agent_name: Option<&str>,
    recent_limit: usize,
    diary_limit: usize,
) -> Result<ContextResult> {
    let recent_limit = recent_limit.clamp(1, 50);
    let diary_limit = diary_limit.clamp(1, 50);
    let profile_val = profile_typed(db, entity, 10)?;
    let recent_drawers = db.list_recent(recent_limit, None, None)?;
    let diary_tail = if let Some(name) = agent_name {
        let wing = format!("wing_{}", normalize_agent_name(name));
        db.get_diary_entries(&wing, diary_limit)?.entries
    } else {
        Vec::new()
    };
    Ok(ContextResult {
        success: true,
        profile: profile_val,
        recent_drawers,
        diary_tail,
    })
}

fn static_profile(db: &Database, entity: &str) -> Result<Vec<StaticFact>> {
    let mut stmt = db.conn.prepare(
        "SELECT predicate, object, valid_from FROM triples
         WHERE subject = ?1 AND valid_until IS NULL
         ORDER BY predicate ASC, object ASC",
    )?;
    let rows = stmt.query_map(params![entity], |r| {
        Ok(StaticFact {
            predicate: r.get(0)?,
            object: r.get(1)?,
            valid_from: r.get(2)?,
        })
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

fn dynamic_profile(db: &Database, entity: &str, limit: usize) -> Result<Vec<DynamicHit>> {
    let resp = db.search_typed(
        &SearchQuery {
            query: entity,
            limit,
            sort_by: SortMode::Recency,
            ..Default::default()
        },
        None,
    )?;
    Ok(resp
        .results
        .into_iter()
        .take(limit)
        .map(|hit| {
            let snippet: String = hit.content.chars().take(200).collect();
            DynamicHit {
                id: hit.id,
                wing: hit.wing,
                room: hit.room,
                filed_at: hit.filed_at,
                snippet,
            }
        })
        .collect())
}

fn normalize_agent_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c == ' ' {
                '_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::knowledge_graph::{AddTripleRequest, KnowledgeGraph};
    use tempfile::TempDir;

    fn test_db() -> (TempDir, Database) {
        let dir = TempDir::new().unwrap();
        let db = Database::open(dir.path().to_str().unwrap()).unwrap();
        (dir, db)
    }

    fn add_open_triple(kg: &KnowledgeGraph<'_>, subject: &str, predicate: &str, object: &str) {
        kg.add_triple_typed(AddTripleRequest {
            subject,
            predicate,
            object,
            valid_from: None,
            valid_to: None,
            source_closet: None,
        })
        .unwrap();
    }

    #[test]
    fn test_profile_static_from_open_triples() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        add_open_triple(&kg, "user", "prefers", "dark mode");
        add_open_triple(&kg, "user", "uses", "vim");
        let p = profile_typed(&db, "user", 10).unwrap();
        assert!(p.success);
        assert_eq!(p.static_facts.len(), 2);
        let preds: Vec<&str> = p
            .static_facts
            .iter()
            .map(|f| f.predicate.as_str())
            .collect();
        assert_eq!(preds, vec!["prefers", "uses"]);
        assert_eq!(p.static_facts[0].object, "dark mode");
        assert_eq!(p.static_facts[1].object, "vim");
    }

    #[test]
    fn test_profile_excludes_closed_facts() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        add_open_triple(&kg, "user", "prefers", "dark mode");
        add_open_triple(&kg, "user", "uses", "vim");
        kg.invalidate("user", "uses", "vim", Some("2026-01-01"))
            .unwrap();
        let p = profile_typed(&db, "user", 10).unwrap();
        assert_eq!(p.static_facts.len(), 1);
        assert_eq!(p.static_facts[0].predicate, "prefers");
    }

    #[test]
    fn test_profile_dynamic_from_recent_matching_drawers() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "unrelated gardening notes", None, "t", None)
            .unwrap();
        let older = db
            .add_drawer("w", "r", "alice likes tea", None, "t", None)
            .unwrap();
        let newer = db
            .add_drawer("w", "r", "alice switched to coffee", None, "t", None)
            .unwrap();
        db.set_authored_at(&older, "2020-01-01 00:00:00").unwrap();
        db.set_authored_at(&newer, "2025-01-01 00:00:00").unwrap();
        let p = profile_typed(&db, "alice", 10).unwrap();
        assert_eq!(p.dynamic.len(), 2);
        assert_eq!(p.dynamic[0].id, newer);
        assert_eq!(p.dynamic[1].id, older);
        assert!(p.dynamic[0].snippet.contains("coffee"));
    }

    #[test]
    fn test_profile_dynamic_respects_limit() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r1", "alice one", None, "t", None)
            .unwrap();
        db.add_drawer("w", "r2", "alice two", None, "t", None)
            .unwrap();
        db.add_drawer("w", "r3", "alice three", None, "t", None)
            .unwrap();
        let p = profile_typed(&db, "alice", 1).unwrap();
        assert_eq!(p.dynamic.len(), 1);
    }

    #[test]
    fn test_profile_unknown_entity_returns_success_empty() {
        let (_dir, db) = test_db();
        let p = profile_typed(&db, "nobody", 10).unwrap();
        assert!(p.success);
        assert_eq!(p.entity, "nobody");
        assert!(p.static_facts.is_empty());
        assert!(p.dynamic.is_empty());
    }

    #[test]
    fn test_profile_excludes_expired_drawers() {
        let (_dir, db) = test_db();
        let live = db
            .add_drawer("w", "r", "alice lives here", None, "t", None)
            .unwrap();
        let dead = db
            .add_drawer("w", "r", "alice expired note", None, "t", None)
            .unwrap();
        db.conn
            .execute(
                "UPDATE drawers SET expires_at = datetime('now', '-1 day') WHERE id = ?1",
                params![dead],
            )
            .unwrap();
        let p = profile_typed(&db, "alice", 10).unwrap();
        let ids: Vec<&str> = p.dynamic.iter().map(|h| h.id.as_str()).collect();
        assert!(ids.contains(&live.as_str()));
        assert!(!ids.contains(&dead.as_str()));
    }

    #[test]
    fn test_context_includes_profile_recent_and_diary() {
        let (_dir, db) = test_db();
        let kg = KnowledgeGraph::new(&db);
        add_open_triple(&kg, "user", "uses", "vim");
        db.add_drawer("w", "r", "recent note about work", None, "t", None)
            .unwrap();
        db.add_drawer(
            "wing_tester",
            "diary",
            "[general] session notes",
            None,
            "tester",
            None,
        )
        .unwrap();
        let ctx = context_typed(&db, "user", Some("tester"), 5, 3).unwrap();
        assert!(ctx.success);
        assert_eq!(ctx.profile.static_facts.len(), 1);
        assert!(!ctx.recent_drawers.is_empty());
        assert_eq!(ctx.diary_tail.len(), 1);
    }

    #[test]
    fn test_context_respects_limits() {
        let (_dir, db) = test_db();
        for i in 0..6 {
            db.add_drawer("w", &format!("r{i}"), &format!("item {i}"), None, "t", None)
                .unwrap();
            db.add_drawer(
                "wing_bot",
                "diary",
                &format!("[t] diary {i}"),
                None,
                "bot",
                None,
            )
            .unwrap();
        }
        let ctx = context_typed(&db, "user", Some("bot"), 2, 1).unwrap();
        assert_eq!(ctx.recent_drawers.len(), 2);
        assert_eq!(ctx.diary_tail.len(), 1);
    }

    #[test]
    fn test_context_empty_palace_succeeds() {
        let (_dir, db) = test_db();
        let ctx = context_typed(&db, "user", Some("ghost"), 5, 3).unwrap();
        assert!(ctx.success);
        assert!(ctx.profile.static_facts.is_empty());
        assert!(ctx.recent_drawers.is_empty());
        assert!(ctx.diary_tail.is_empty());
    }

    #[test]
    fn test_context_diary_absent_when_agent_unknown() {
        let (_dir, db) = test_db();
        db.add_drawer("w", "r", "something", None, "t", None)
            .unwrap();
        let ctx = context_typed(&db, "user", Some("unknown_agent"), 5, 3).unwrap();
        assert!(ctx.diary_tail.is_empty());
        let ctx2 = context_typed(&db, "user", None, 5, 3).unwrap();
        assert!(ctx2.diary_tail.is_empty());
    }
}
