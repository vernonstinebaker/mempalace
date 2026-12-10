use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::{Database, PalaceError, SearchQuery, SortMode};
use crate::embed::Embedder;
use crate::hallways;
use crate::import_sessions::{self, SessionSource};
use crate::indexer;
use crate::knowledge_graph::{AddTripleRequest, Direction, KnowledgeGraph, SupersedeRequest};
use crate::profile;
use crate::validate;

// ── Protocol / AAAK strings ───────────────────────────────────────────────────

const PALACE_PROTOCOL: &str = "\
IMPORTANT — MemPalace Memory Protocol:
1. ON WAKE-UP: Call mempalace_status to load palace overview + AAAK spec.
2. BEFORE RESPONDING about any person, project, or past event: call mempalace_kg_query or mempalace_search FIRST. Never guess — verify.
3. IF UNSURE about a fact (name, gender, age, relationship): say \"let me check\" and query the palace. Wrong is worse than slow.
4. AFTER EACH SESSION: call mempalace_diary_write to record what happened, what you learned, what matters.
5. WHEN FACTS CHANGE: call mempalace_kg_invalidate on the old fact, mempalace_kg_add for the new one.

This protocol ensures the AI KNOWS before it speaks. Storage is not memory — but storage + this protocol = memory.";

const AAAK_SPEC: &str = "\
AAAK is a compressed memory dialect that MemPalace uses for efficient storage.
It is designed to be readable by both humans and LLMs without decoding.

FORMAT:
  ENTITIES: 3-letter uppercase codes. ALC=Alice, JOR=Jordan, RIL=Riley, MAX=Max, BEN=Ben.
  EMOTIONS: *action markers* before/during text. *warm*=joy, *fierce*=determined, *raw*=vulnerable, *bloom*=tenderness.
  STRUCTURE: Pipe-separated fields. FAM: family | PROJ: projects | ⚠: warnings/reminders.
  DATES: ISO format (2026-03-31). COUNTS: Nx = N mentions (e.g., 570x).
  IMPORTANCE: ★ to ★★★★★ (1-5 scale).
  HALLS: hall_facts, hall_events, hall_discoveries, hall_preferences, hall_advice.
  WINGS: wing_user, wing_agent, wing_team, wing_code, wing_myproject, wing_hardware, wing_ue5, wing_ai_research.
  ROOMS: Hyphenated slugs representing named ideas (e.g., chromadb-setup, gpu-pricing).

EXAMPLE:
  FAM: ALC→♡JOR | 2D(kids): RIL(18,sports) MAX(11,chess+swimming) | BEN(contributor)

Read AAAK naturally — expand codes mentally, treat *markers* as emotional context.
When WRITING AAAK: use entity codes, mark emotions, keep structure tight.";

// ── Tools JSON ────────────────────────────────────────────────────────────────

pub(crate) const TOOLS_JSON: &str = concat!(
    "[",
    r#"{"name":"mempalace_status","description":"Palace overview \u2014 total drawers, wing and room counts, vector health","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_list_wings","description":"List all wings with drawer counts","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_list_rooms","description":"List rooms within a wing (or all rooms if no wing given)","inputSchema":{"type":"object","properties":{"wing":{"type":"string","description":"Wing to list rooms for (optional)"}}}},"#,
    r#"{"name":"mempalace_get_taxonomy","description":"Full taxonomy: wing \u2192 room \u2192 drawer count","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_get_aaak_spec","description":"Get the AAAK dialect specification \u2014 the compressed memory format MemPalace uses. Call this if you need to read or write AAAK-compressed memories.","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_kg_query","description":"Query the knowledge graph for an entity's relationships. Returns typed facts with temporal validity. E.g. 'Max' \u2192 child_of Alice, loves chess, does swimming. Filter by date with as_of to see what was true at a point in time.","inputSchema":{"type":"object","properties":{"entity":{"type":"string","description":"Entity to query (e.g. 'Max', 'MyProject', 'Alice')"},"as_of":{"type":"string","description":"Date filter \u2014 only facts valid at this date (YYYY-MM-DD, optional)"},"direction":{"type":"string","description":"outgoing (entity\u2192?), incoming (?\u2192entity), or both (default: both)"}},"required":["entity"]}},"#,
    r#"{"name":"mempalace_kg_add","description":"Add a fact to the knowledge graph. Subject \u2192 predicate \u2192 object with optional time window. E.g. ('Max', 'started_school', 'Year 7', valid_from='2026-09-01'). valid_to sets an end date without needing a separate invalidate call.","inputSchema":{"type":"object","properties":{"subject":{"type":"string","description":"The entity doing/being something"},"predicate":{"type":"string","description":"The relationship type (e.g. 'loves', 'works_on', 'daughter_of')"},"object":{"type":"string","description":"The entity being connected to"},"valid_from":{"type":"string","description":"When this became true (YYYY-MM-DD, optional)"},"valid_to":{"type":"string","description":"When this stopped being true (YYYY-MM-DD, optional)"},"source_closet":{"type":"string","description":"Closet ID where this fact appears (optional)"},"source_file":{"type":"string","description":"Source file path (optional)"},"source_drawer_id":{"type":"string","description":"Drawer this fact was mined from (optional)"}},"required":["subject","predicate","object"]}},"#,
    r#"{"name":"mempalace_kg_invalidate","description":"Mark a fact as no longer true. E.g. ankle injury resolved, job ended, moved house.","inputSchema":{"type":"object","properties":{"subject":{"type":"string","description":"Entity"},"predicate":{"type":"string","description":"Relationship"},"object":{"type":"string","description":"Connected entity"},"ended":{"type":"string","description":"When it stopped being true (YYYY-MM-DD, default: today)"}},"required":["subject","predicate","object"]}},"#,
    r#"{"name":"mempalace_kg_supersede","description":"Atomically replace a fact: close old_object and open new_object at the same instant (half-open validity). Prefer this over invalidate+add when a value changes.","inputSchema":{"type":"object","properties":{"subject":{"type":"string"},"predicate":{"type":"string"},"old_object":{"type":"string"},"new_object":{"type":"string"},"at":{"type":"string","description":"ISO datetime of the change (default: now)"}},"required":["subject","predicate","old_object","new_object"]}},"#,
    r#"{"name":"mempalace_kg_timeline","description":"Chronological timeline of facts. Shows the story of an entity (or everything) in order.","inputSchema":{"type":"object","properties":{"entity":{"type":"string","description":"Entity to get timeline for (optional \u2014 omit for full timeline)"},"limit":{"type":"integer","description":"Max facts to return (optional)"},"offset":{"type":"integer","description":"Offset for pagination (default: 0)"}}}},"#,
    r#"{"name":"mempalace_kg_stats","description":"Knowledge graph overview: entities, triples, current vs expired facts, relationship types.","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_traverse","description":"Walk the palace graph from a room. Shows connected ideas across wings \u2014 the tunnels. Like following a thread through the palace: start at 'chromadb-setup' in wing_code, discover it connects to wing_myproject (planning) and wing_user (feelings about it).","inputSchema":{"type":"object","properties":{"start_room":{"type":"string","description":"Room to start from (e.g. 'chromadb-setup', 'riley-school')"},"max_hops":{"type":"integer","description":"How many connections to follow (default: 2)"}},"required":["start_room"]}},"#,
    r#"{"name":"mempalace_find_tunnels","description":"Find rooms that bridge two wings \u2014 the hallways connecting different domains. E.g. what topics connect wing_code to wing_team?","inputSchema":{"type":"object","properties":{"wing_a":{"type":"string","description":"First wing (optional)"},"wing_b":{"type":"string","description":"Second wing (optional)"}}}},"#,
    r#"{"name":"mempalace_graph_stats","description":"Palace graph overview: total rooms, tunnel connections, edges between wings.","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_search","description":"Semantic search with pagination. Returns results array, total count, limit, offset. Use sort_by=relevance (default), recency (newest first), or hybrid (relevance + recency boost). Optional source_file filter and max_distance cutoff (0 disables). Expired drawers are hidden unless include_expired=true.","inputSchema":{"type":"object","properties":{"query":{"type":"string","description":"What to search for"},"limit":{"type":"integer","description":"Max results (default 5)"},"offset":{"type":"integer","description":"Offset for pagination (default 0)"},"wing":{"type":"string","description":"Filter by wing (optional)"},"room":{"type":"string","description":"Filter by room (optional)"},"filed_after":{"type":"string","description":"Only results filed after this ISO datetime (optional)"},"filed_before":{"type":"string","description":"Only results filed before this ISO datetime (optional)"},"source_file":{"type":"string","description":"Exact source_file metadata filter (optional)"},"max_distance":{"type":"number","description":"Max cosine distance for vector hits (optional; 0 disables)"},"sort_by":{"type":"string","description":"Sort mode: relevance, recency, or hybrid (default: relevance)"},"include_expired":{"type":"boolean","description":"Include expired drawers (default false)"}},"required":["query"]}},"#,
    r#"{"name":"mempalace_check_duplicate","description":"Check if content already exists in the palace before filing","inputSchema":{"type":"object","properties":{"content":{"type":"string","description":"Content to check"},"threshold":{"type":"number","description":"Similarity threshold 0-1 (default 0.9)"}},"required":["content"]}},"#,
    r#"{"name":"mempalace_add_drawer","description":"File verbatim content into the palace. Checks for duplicates first.","inputSchema":{"type":"object","properties":{"wing":{"type":"string","description":"Wing (project name)"},"room":{"type":"string","description":"Room (aspect: backend, decisions, meetings...)"},"content":{"type":"string","description":"Verbatim content to store \u2014 exact words, never summarized"},"source_file":{"type":"string","description":"Where this came from (optional)"},"added_by":{"type":"string","description":"Who is filing this (default: mcp)"},"expires_at":{"type":"string","description":"Optional ISO datetime after which the drawer is hidden from reads"}},"required":["wing","room","content"]}},"#,
    r#"{"name":"mempalace_delete_drawer","description":"Delete a drawer by ID. Irreversible.","inputSchema":{"type":"object","properties":{"drawer_id":{"type":"string","description":"ID of the drawer to delete"}},"required":["drawer_id"]}},"#,
    r#"{"name":"mempalace_update_drawer","description":"Update the content (and optionally wing/room) of an existing drawer by ID. Re-embeds and re-indexes automatically. Use this to correct facts, update paths, or revise stored text without deleting and re-adding.","inputSchema":{"type":"object","properties":{"drawer_id":{"type":"string","description":"ID of the drawer to update"},"content":{"type":"string","description":"New content to store"},"wing":{"type":"string","description":"New wing (optional — keeps existing if omitted)"},"room":{"type":"string","description":"New room (optional — keeps existing if omitted)"}},"required":["drawer_id","content"]}},"#,
    r#"{"name":"mempalace_bulk_replace","description":"Find-and-replace a string across ALL drawer content in the palace. Returns count of updated drawers. Useful for bulk corrections like renamed paths, people, or projects.","inputSchema":{"type":"object","properties":{"find":{"type":"string","description":"Exact string to find"},"replace":{"type":"string","description":"String to replace it with"},"wing":{"type":"string","description":"Limit to this wing only (optional)"}},"required":["find","replace"]}},"#,
    r#"{"name":"mempalace_checkpoint","description":"Batch-file drawers with semantic dedup, then optionally write a diary entry. Partial: one bad item does not abort others.","inputSchema":{"type":"object","properties":{"items":{"type":"array","description":"Array of {wing, room, content} objects"},"diary":{"type":"object","description":"Optional {agent_name, entry, topic}"},"dedup_threshold":{"type":"number","description":"Similarity threshold (default 0.9)"},"added_by":{"type":"string"}},"required":["items"]}},"#,
    r#"{"name":"mempalace_delete_by_source","description":"Delete drawers whose source_file exactly matches. Dry-run by default.","inputSchema":{"type":"object","properties":{"source_file":{"type":"string"},"dry_run":{"type":"boolean","description":"Default true \u2014 preview only"}},"required":["source_file"]}},"#,
    r#"{"name":"mempalace_sync","description":"Prune drawers whose source_file no longer exists. Dry-run unless apply=true.","inputSchema":{"type":"object","properties":{"apply":{"type":"boolean","description":"Delete missing sources (default false)"},"wing":{"type":"string"},"project_dir":{"type":"string"}}}},"#,
    r#"{"name":"mempalace_mine","description":"Index a directory of text files into the palace. dry_run counts without writing.","inputSchema":{"type":"object","properties":{"source":{"type":"string","description":"Directory to index"},"wing":{"type":"string"},"limit":{"type":"integer","description":"Max files (0 = all)"},"dry_run":{"type":"boolean"}},"required":["source"]}},"#,
    r#"{"name":"mempalace_purge_expired","description":"Hard-delete drawers whose expires_at has passed. Dry-run by default.","inputSchema":{"type":"object","properties":{"dry_run":{"type":"boolean","description":"Default true \u2014 preview only"}}}},"#,
    r#"{"name":"mempalace_profile","description":"Derived user/entity profile: open KG triples (static) plus recent matching drawers (dynamic). No LLM.","inputSchema":{"type":"object","properties":{"entity":{"type":"string","description":"KG subject / search term (default user)"},"dynamic_limit":{"type":"integer","description":"Max recent matching drawers (default 10, max 50)"}}}},"#,
    r#"{"name":"mempalace_context","description":"One-call session start: profile + recent drawers + diary tail.","inputSchema":{"type":"object","properties":{"entity":{"type":"string","description":"Profile entity (default user)"},"agent_name":{"type":"string","description":"Diary agent (optional)"},"recent_limit":{"type":"integer","description":"Recent drawers (default 5)"},"diary_limit":{"type":"integer","description":"Diary entries (default 3)"}}}},"#,
    r#"{"name":"mempalace_memory","description":"Call automatically whenever the user shares a durable fact, preference, or decision. action=save files content (defaults wing=memory, room=slug of first words). action=forget deletes by drawer_id.","inputSchema":{"type":"object","properties":{"action":{"type":"string","description":"save or forget"},"content":{"type":"string"},"wing":{"type":"string"},"room":{"type":"string"},"drawer_id":{"type":"string"},"expires_at":{"type":"string"}},"required":["action"]}},"#,
    r#"{"name":"mempalace_recall","description":"Search memory. Always call before answering questions about the user, past work, or prior decisions.","inputSchema":{"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer","description":"Max memories (default 5)"},"wing":{"type":"string"},"room":{"type":"string"}},"required":["query"]}},"#,
    r#"{"name":"mempalace_diary_write","description":"Write to your personal agent diary in AAAK format. Your observations, thoughts, what you worked on, what matters. Each agent has their own diary with full history. Write in AAAK for compression \u2014 e.g. 'SESSION:2026-04-04|built.palace.graph+diary.tools|ALC.req:agent.diaries.in.aaak|\u2605\u2605\u2605'. Use entity codes from the AAAK spec.","inputSchema":{"type":"object","properties":{"agent_name":{"type":"string","description":"Your name \u2014 each agent gets their own diary wing"},"entry":{"type":"string","description":"Your diary entry in AAAK format \u2014 compressed, entity-coded, emotion-marked"},"topic":{"type":"string","description":"Topic tag (optional, default: general)"}},"required":["agent_name","entry"]}},"#,
    r#"{"name":"mempalace_diary_read","description":"Read your recent diary entries (in AAAK). See what past versions of yourself recorded \u2014 your journal across sessions.","inputSchema":{"type":"object","properties":{"agent_name":{"type":"string","description":"Your name \u2014 each agent gets their own diary wing"},"last_n":{"type":"integer","description":"Number of recent entries to read (default: 10)"}},"required":["agent_name"]}},"#,
    r#"{"name":"mempalace_import_sessions","description":"Import agent sessions into the palace so they become searchable memory. Sources: opencode, codex, grok (Grok Build), zcode, antigravity. source=auto (default) imports from every store found on this machine; a specific name imports only that store. Defaults to incremental (only new/changed sessions); full=true re-imports all.","inputSchema":{"type":"object","properties":{"source":{"type":"string","enum":["auto","opencode","codex","grok","zcode","antigravity"],"description":"Which session store to import (default: auto)"},"oc_db_path":{"type":"string","description":"Path override for opencode.db / zcode db (optional)"},"full":{"type":"boolean","description":"Re-import all sessions instead of incremental (default: false)"}}}},"#,
    r#"{"name":"mempalace_list_recent","description":"List recently filed content, ordered by filed_at descending. Use this when you need to know what's new.","inputSchema":{"type":"object","properties":{"limit":{"type":"integer","description":"Max results (default 20)"},"wing":{"type":"string","description":"Filter by wing (optional)"},"since":{"type":"string","description":"Only entries filed after this ISO datetime"}}}},"#,
    r#"{"name":"mempalace_export","description":"Export drawers as JSON Lines. Filter by wing and/or room.","inputSchema":{"type":"object","properties":{"wing":{"type":"string","description":"Filter by wing (optional)"},"room":{"type":"string","description":"Filter by room (optional)"}}}},"#,
    r#"{"name":"mempalace_export_kg","description":"Export knowledge graph triples as JSON.","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_backup","description":"Backup the entire palace database by copying the DB file. Returns the backup path.","inputSchema":{"type":"object","properties":{"path":{"type":"string","description":"Destination path for the backup (default: ~/.local/share/mempalace/backups/<timestamp>.db)"}}}},"#,
    r#"{"name":"mempalace_restore","description":"Restore the palace from a backup file. WARNING: replaces current data.","inputSchema":{"type":"object","properties":{"path":{"type":"string","description":"Path to the backup .db file to restore from"}},"required":["path"]}},"#,
    r#"{"name":"mempalace_repair","description":"Reindex all drawers (backfill missing embeddings). Use when vector health shows divergence or after importing many sessions.","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_reconnect","description":"Rebuild FTS index and re-probe vector health. Use after external writes or when search returns unexpected results.","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_wal_log","description":"Read write-ahead log entries (audit trail). Returns last N entries newest-first.","inputSchema":{"type":"object","properties":{"limit":{"type":"integer","description":"Max entries to return (default 20)"}}}},"#,
    r#"{"name":"mempalace_create_tunnel","description":"Create an explicit cross-wing tunnel linking ideas in different wings.","inputSchema":{"type":"object","properties":{"source_wing":{"type":"string","description":"Source wing"},"source_room":{"type":"string","description":"Source room"},"target_wing":{"type":"string","description":"Target wing"},"target_room":{"type":"string","description":"Target room"},"label":{"type":"string","description":"Optional label for this tunnel"},"source_drawer_id":{"type":"string"},"target_drawer_id":{"type":"string"}},"required":["source_wing","source_room","target_wing","target_room"]}},"#,
    r#"{"name":"mempalace_list_tunnels","description":"List explicit cross-wing tunnels, optionally filtered by wing.","inputSchema":{"type":"object","properties":{"wing":{"type":"string","description":"Filter by wing (optional)"}}}},"#,
    r#"{"name":"mempalace_delete_tunnel","description":"Delete an explicit cross-wing tunnel by ID.","inputSchema":{"type":"object","properties":{"tunnel_id":{"type":"string","description":"Tunnel ID to delete"}},"required":["tunnel_id"]}},"#,
    r#"{"name":"mempalace_follow_tunnels","description":"Follow explicit tunnels from a wing/room to see connected ideas in other wings.","inputSchema":{"type":"object","properties":{"wing":{"type":"string","description":"Wing name"},"room":{"type":"string","description":"Room name"}},"required":["wing","room"]}},"#,
    r#"{"name":"mempalace_get_drawer","description":"Fetch a single drawer by ID with full content and metadata.","inputSchema":{"type":"object","properties":{"drawer_id":{"type":"string","description":"ID of the drawer to fetch"}},"required":["drawer_id"]}},"#,
    r#"{"name":"mempalace_list_drawers","description":"Paginated drawer listing with wing/room filters. Returns content previews (first 200 chars) with total count.","inputSchema":{"type":"object","properties":{"wing":{"type":"string","description":"Filter by wing (optional)"},"room":{"type":"string","description":"Filter by room (optional)"},"limit":{"type":"integer","description":"Max results (default 20, max 100)"},"offset":{"type":"integer","description":"Offset for pagination (default 0)"},"since":{"type":"string","description":"Only drawers filed at or after this ISO datetime"},"before":{"type":"string","description":"Only drawers filed before this ISO datetime"},"include_expired":{"type":"boolean","description":"Include expired drawers (default false)"}}}},"#,
    r#"{"name":"mempalace_integrity","description":"Run integrity checks across all indices (FTS, vectors, triples, tunnels). Returns health report with any issues found.","inputSchema":{"type":"object","properties":{}}},"#,
    r#"{"name":"mempalace_list_hallways","description":"List structural hallways (entity co-occurrence graph) optionally filtered by wing.","inputSchema":{"type":"object","properties":{"wing":{"type":"string"}}}},"#,
    r#"{"name":"mempalace_delete_hallway","description":"Delete a hallway by ID.","inputSchema":{"type":"object","properties":{"hallway_id":{"type":"string"}},"required":["hallway_id"]}}"#,
    "]"
);

// ── ToolKind & ToolCall Registry ──────────────────────────────────────────────

/// Canonical tool identity — single source of truth for `is_mutating`,
/// `is_light`, and `readOnlyHint` annotations in `tools/list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) enum ToolKind {
    #[serde(rename = "mempalace_status")]
    Status,
    #[serde(rename = "mempalace_list_wings")]
    ListWings,
    #[serde(rename = "mempalace_list_rooms")]
    ListRooms,
    #[serde(rename = "mempalace_get_taxonomy")]
    GetTaxonomy,
    #[serde(rename = "mempalace_get_aaak_spec")]
    GetAaakSpec,
    #[serde(rename = "mempalace_kg_query")]
    KgQuery,
    #[serde(rename = "mempalace_kg_add")]
    KgAdd,
    #[serde(rename = "mempalace_kg_invalidate")]
    KgInvalidate,
    #[serde(rename = "mempalace_kg_supersede")]
    KgSupersede,
    #[serde(rename = "mempalace_kg_timeline")]
    KgTimeline,
    #[serde(rename = "mempalace_kg_stats")]
    KgStats,
    #[serde(rename = "mempalace_traverse")]
    Traverse,
    #[serde(rename = "mempalace_find_tunnels")]
    FindTunnels,
    #[serde(rename = "mempalace_graph_stats")]
    GraphStats,
    #[serde(rename = "mempalace_search")]
    Search,
    #[serde(rename = "mempalace_check_duplicate")]
    CheckDuplicate,
    #[serde(rename = "mempalace_add_drawer")]
    AddDrawer,
    #[serde(rename = "mempalace_delete_drawer")]
    DeleteDrawer,
    #[serde(rename = "mempalace_update_drawer")]
    UpdateDrawer,
    #[serde(rename = "mempalace_bulk_replace")]
    BulkReplace,
    #[serde(rename = "mempalace_checkpoint")]
    Checkpoint,
    #[serde(rename = "mempalace_delete_by_source")]
    DeleteBySource,
    #[serde(rename = "mempalace_sync")]
    Sync,
    #[serde(rename = "mempalace_mine")]
    Mine,
    #[serde(rename = "mempalace_purge_expired")]
    PurgeExpired,
    #[serde(rename = "mempalace_profile")]
    Profile,
    #[serde(rename = "mempalace_context")]
    Context,
    #[serde(rename = "mempalace_memory")]
    Memory,
    #[serde(rename = "mempalace_recall")]
    Recall,
    #[serde(rename = "mempalace_diary_write")]
    DiaryWrite,
    #[serde(rename = "mempalace_diary_read")]
    DiaryRead,
    #[serde(rename = "mempalace_import_sessions")]
    ImportSessions,
    #[serde(rename = "mempalace_list_recent")]
    ListRecent,
    #[serde(rename = "mempalace_export")]
    Export,
    #[serde(rename = "mempalace_export_kg")]
    ExportKg,
    #[serde(rename = "mempalace_backup")]
    Backup,
    #[serde(rename = "mempalace_restore")]
    Restore,
    #[serde(rename = "mempalace_repair")]
    Repair,
    #[serde(rename = "mempalace_reconnect")]
    Reconnect,
    #[serde(rename = "mempalace_wal_log")]
    WalLog,
    #[serde(rename = "mempalace_create_tunnel")]
    CreateTunnel,
    #[serde(rename = "mempalace_list_tunnels")]
    ListTunnels,
    #[serde(rename = "mempalace_delete_tunnel")]
    DeleteTunnel,
    #[serde(rename = "mempalace_follow_tunnels")]
    FollowTunnels,
    #[serde(rename = "mempalace_get_drawer")]
    GetDrawer,
    #[serde(rename = "mempalace_list_drawers")]
    ListDrawers,
    #[serde(rename = "mempalace_integrity")]
    Integrity,
    #[serde(rename = "mempalace_list_hallways")]
    ListHallways,
    #[serde(rename = "mempalace_delete_hallway")]
    DeleteHallway,
}

impl ToolKind {
    /// Tools that mutate the palace. The process writer flock is acquired for
    /// the duration of these calls only (Phase 28).
    pub(crate) const fn is_mutating(self) -> bool {
        match self {
            Self::AddDrawer
            | Self::Backup
            | Self::BulkReplace
            | Self::Checkpoint
            | Self::CreateTunnel
            | Self::DeleteBySource
            | Self::DeleteDrawer
            | Self::DeleteHallway
            | Self::DeleteTunnel
            | Self::DiaryWrite
            | Self::ImportSessions
            | Self::KgAdd
            | Self::KgInvalidate
            | Self::KgSupersede
            | Self::Memory
            | Self::Mine
            | Self::PurgeExpired
            | Self::Reconnect
            | Self::Repair
            | Self::Restore
            | Self::Sync
            | Self::UpdateDrawer => true,
            Self::CheckDuplicate
            | Self::Context
            | Self::DiaryRead
            | Self::Export
            | Self::ExportKg
            | Self::FindTunnels
            | Self::FollowTunnels
            | Self::GetAaakSpec
            | Self::GetDrawer
            | Self::GetTaxonomy
            | Self::GraphStats
            | Self::Integrity
            | Self::KgQuery
            | Self::KgStats
            | Self::KgTimeline
            | Self::ListDrawers
            | Self::ListHallways
            | Self::ListRecent
            | Self::ListRooms
            | Self::ListTunnels
            | Self::ListWings
            | Self::Profile
            | Self::Recall
            | Self::Search
            | Self::Status
            | Self::Traverse
            | Self::WalLog => false,
        }
    }

    /// 4-tool subset exposed when running with `--light` (upstream v3.10 #2412).
    pub(crate) const fn is_light(self) -> bool {
        match self {
            Self::Context | Self::Memory | Self::Recall | Self::Status => true,
            Self::AddDrawer
            | Self::Backup
            | Self::BulkReplace
            | Self::CheckDuplicate
            | Self::Checkpoint
            | Self::CreateTunnel
            | Self::DeleteBySource
            | Self::DeleteDrawer
            | Self::DeleteHallway
            | Self::DeleteTunnel
            | Self::DiaryRead
            | Self::DiaryWrite
            | Self::Export
            | Self::ExportKg
            | Self::FindTunnels
            | Self::FollowTunnels
            | Self::GetAaakSpec
            | Self::GetDrawer
            | Self::GetTaxonomy
            | Self::GraphStats
            | Self::ImportSessions
            | Self::Integrity
            | Self::KgAdd
            | Self::KgInvalidate
            | Self::KgQuery
            | Self::KgStats
            | Self::KgSupersede
            | Self::KgTimeline
            | Self::ListDrawers
            | Self::ListHallways
            | Self::ListRecent
            | Self::ListRooms
            | Self::ListTunnels
            | Self::ListWings
            | Self::Mine
            | Self::Profile
            | Self::PurgeExpired
            | Self::Reconnect
            | Self::Repair
            | Self::Restore
            | Self::Search
            | Self::Sync
            | Self::Traverse
            | Self::UpdateDrawer
            | Self::WalLog => false,
        }
    }
}

// ── Typed Tool Argument Structs ───────────────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
pub(crate) struct EmptyArgs {}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct OptionalWingArgs {
    #[serde(default)]
    pub wing: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct KgQueryArgs {
    pub entity: String,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub direction: Option<Direction>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct KgAddArgs {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    #[serde(default)]
    pub valid_from: Option<String>,
    #[serde(default)]
    pub valid_to: Option<String>,
    #[serde(default)]
    pub source_closet: Option<String>,
    #[serde(default)]
    pub source_file: Option<String>,
    #[serde(default)]
    pub source_drawer_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct KgInvalidateArgs {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    #[serde(default)]
    pub ended: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct KgSupersedeArgs {
    pub subject: String,
    pub predicate: String,
    pub old_object: String,
    pub new_object: String,
    #[serde(default)]
    pub at: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct KgTimelineArgs {
    #[serde(default)]
    pub entity: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TraverseArgs {
    pub start_room: String,
    #[serde(default)]
    pub max_hops: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct FindTunnelsArgs {
    #[serde(default)]
    pub wing_a: Option<String>,
    #[serde(default)]
    pub wing_b: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SearchArgs {
    pub query: String,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub room: Option<String>,
    #[serde(default)]
    pub filed_after: Option<String>,
    #[serde(default)]
    pub filed_before: Option<String>,
    #[serde(default)]
    pub source_file: Option<String>,
    #[serde(default)]
    pub max_distance: Option<f64>,
    #[serde(default)]
    pub sort_by: Option<SortMode>,
    #[serde(default)]
    pub include_expired: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CheckDuplicateArgs {
    pub content: String,
    #[serde(default)]
    pub threshold: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AddDrawerArgs {
    pub wing: String,
    pub room: String,
    pub content: String,
    #[serde(default)]
    pub source_file: Option<String>,
    #[serde(default)]
    pub added_by: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DrawerIdArgs {
    pub drawer_id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UpdateDrawerArgs {
    pub drawer_id: String,
    pub content: String,
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub room: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BulkReplaceArgs {
    pub find: String,
    pub replace: String,
    #[serde(default)]
    pub wing: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CheckpointDiaryArgs {
    pub agent_name: String,
    pub entry: String,
    #[serde(default)]
    pub topic: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CheckpointArgs {
    pub items: Vec<crate::db::CheckpointItem>,
    #[serde(default)]
    pub diary: Option<CheckpointDiaryArgs>,
    #[serde(default)]
    pub dedup_threshold: Option<f64>,
    #[serde(default)]
    pub added_by: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DeleteBySourceArgs {
    pub source_file: String,
    #[serde(default)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct SyncArgs {
    #[serde(default)]
    pub apply: Option<bool>,
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub project_dir: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MineArgs {
    pub source: String,
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PurgeExpiredArgs {
    #[serde(default)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ProfileArgs {
    #[serde(default)]
    pub entity: Option<String>,
    #[serde(default)]
    pub dynamic_limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ContextArgs {
    #[serde(default)]
    pub entity: Option<String>,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub recent_limit: Option<usize>,
    #[serde(default)]
    pub diary_limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub(crate) enum MemoryAction {
    Save {
        content: String,
        #[serde(default)]
        wing: Option<String>,
        #[serde(default)]
        room: Option<String>,
        #[serde(default)]
        expires_at: Option<String>,
    },
    Forget {
        drawer_id: String,
    },
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecallArgs {
    pub query: String,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub room: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DiaryWriteArgs {
    pub agent_name: String,
    pub entry: String,
    #[serde(default)]
    pub topic: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DiaryReadArgs {
    pub agent_name: String,
    #[serde(default)]
    pub last_n: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ImportSessionsArgs {
    #[serde(default)]
    pub source: Option<SessionSource>,
    #[serde(default)]
    pub oc_db_path: Option<String>,
    #[serde(default)]
    pub full: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListRecentArgs {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ExportArgs {
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub room: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct BackupArgs {
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RestoreArgs {
    pub path: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct WalLogArgs {
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreateTunnelArgs {
    pub source_wing: String,
    pub source_room: String,
    pub target_wing: String,
    pub target_room: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub source_drawer_id: Option<String>,
    #[serde(default)]
    pub target_drawer_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DeleteTunnelArgs {
    pub tunnel_id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FollowTunnelsArgs {
    pub wing: String,
    pub room: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListDrawersArgs {
    #[serde(default)]
    pub wing: Option<String>,
    #[serde(default)]
    pub room: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub before: Option<String>,
    #[serde(default)]
    pub include_expired: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DeleteHallwayArgs {
    pub hallway_id: String,
}

/// Typed discriminated union covering all 49 MCP tools.
#[derive(Debug, Deserialize)]
#[serde(tag = "name", content = "arguments")]
pub(crate) enum ToolCall {
    #[serde(rename = "mempalace_status")]
    Status(EmptyArgs),
    #[serde(rename = "mempalace_list_wings")]
    ListWings(EmptyArgs),
    #[serde(rename = "mempalace_list_rooms")]
    ListRooms(OptionalWingArgs),
    #[serde(rename = "mempalace_get_taxonomy")]
    GetTaxonomy(EmptyArgs),
    #[serde(rename = "mempalace_get_aaak_spec")]
    GetAaakSpec(EmptyArgs),
    #[serde(rename = "mempalace_kg_query")]
    KgQuery(KgQueryArgs),
    #[serde(rename = "mempalace_kg_add")]
    KgAdd(Box<KgAddArgs>),
    #[serde(rename = "mempalace_kg_invalidate")]
    KgInvalidate(KgInvalidateArgs),
    #[serde(rename = "mempalace_kg_supersede")]
    KgSupersede(Box<KgSupersedeArgs>),
    #[serde(rename = "mempalace_kg_timeline")]
    KgTimeline(KgTimelineArgs),
    #[serde(rename = "mempalace_kg_stats")]
    KgStats(EmptyArgs),
    #[serde(rename = "mempalace_traverse")]
    Traverse(TraverseArgs),
    #[serde(rename = "mempalace_find_tunnels")]
    FindTunnels(FindTunnelsArgs),
    #[serde(rename = "mempalace_graph_stats")]
    GraphStats(EmptyArgs),
    #[serde(rename = "mempalace_search")]
    Search(Box<SearchArgs>),
    #[serde(rename = "mempalace_check_duplicate")]
    CheckDuplicate(CheckDuplicateArgs),
    #[serde(rename = "mempalace_add_drawer")]
    AddDrawer(Box<AddDrawerArgs>),
    #[serde(rename = "mempalace_delete_drawer")]
    DeleteDrawer(DrawerIdArgs),
    #[serde(rename = "mempalace_update_drawer")]
    UpdateDrawer(UpdateDrawerArgs),
    #[serde(rename = "mempalace_bulk_replace")]
    BulkReplace(BulkReplaceArgs),
    #[serde(rename = "mempalace_checkpoint")]
    Checkpoint(Box<CheckpointArgs>),
    #[serde(rename = "mempalace_delete_by_source")]
    DeleteBySource(DeleteBySourceArgs),
    #[serde(rename = "mempalace_sync")]
    Sync(SyncArgs),
    #[serde(rename = "mempalace_mine")]
    Mine(MineArgs),
    #[serde(rename = "mempalace_purge_expired")]
    PurgeExpired(PurgeExpiredArgs),
    #[serde(rename = "mempalace_profile")]
    Profile(ProfileArgs),
    #[serde(rename = "mempalace_context")]
    Context(ContextArgs),
    #[serde(rename = "mempalace_memory")]
    Memory(MemoryAction),
    #[serde(rename = "mempalace_recall")]
    Recall(RecallArgs),
    #[serde(rename = "mempalace_diary_write")]
    DiaryWrite(DiaryWriteArgs),
    #[serde(rename = "mempalace_diary_read")]
    DiaryRead(DiaryReadArgs),
    #[serde(rename = "mempalace_import_sessions")]
    ImportSessions(ImportSessionsArgs),
    #[serde(rename = "mempalace_list_recent")]
    ListRecent(ListRecentArgs),
    #[serde(rename = "mempalace_export")]
    Export(ExportArgs),
    #[serde(rename = "mempalace_export_kg")]
    ExportKg(EmptyArgs),
    #[serde(rename = "mempalace_backup")]
    Backup(BackupArgs),
    #[serde(rename = "mempalace_restore")]
    Restore(RestoreArgs),
    #[serde(rename = "mempalace_repair")]
    Repair(EmptyArgs),
    #[serde(rename = "mempalace_reconnect")]
    Reconnect(EmptyArgs),
    #[serde(rename = "mempalace_wal_log")]
    WalLog(WalLogArgs),
    #[serde(rename = "mempalace_create_tunnel")]
    CreateTunnel(Box<CreateTunnelArgs>),
    #[serde(rename = "mempalace_list_tunnels")]
    ListTunnels(OptionalWingArgs),
    #[serde(rename = "mempalace_delete_tunnel")]
    DeleteTunnel(DeleteTunnelArgs),
    #[serde(rename = "mempalace_follow_tunnels")]
    FollowTunnels(FollowTunnelsArgs),
    #[serde(rename = "mempalace_get_drawer")]
    GetDrawer(DrawerIdArgs),
    #[serde(rename = "mempalace_list_drawers")]
    ListDrawers(Box<ListDrawersArgs>),
    #[serde(rename = "mempalace_integrity")]
    Integrity(EmptyArgs),
    #[serde(rename = "mempalace_list_hallways")]
    ListHallways(OptionalWingArgs),
    #[serde(rename = "mempalace_delete_hallway")]
    DeleteHallway(DeleteHallwayArgs),
}

impl ToolCall {
    pub(crate) const fn kind(&self) -> ToolKind {
        match self {
            Self::Status(_) => ToolKind::Status,
            Self::ListWings(_) => ToolKind::ListWings,
            Self::ListRooms(_) => ToolKind::ListRooms,
            Self::GetTaxonomy(_) => ToolKind::GetTaxonomy,
            Self::GetAaakSpec(_) => ToolKind::GetAaakSpec,
            Self::KgQuery(_) => ToolKind::KgQuery,
            Self::KgAdd(_) => ToolKind::KgAdd,
            Self::KgInvalidate(_) => ToolKind::KgInvalidate,
            Self::KgSupersede(_) => ToolKind::KgSupersede,
            Self::KgTimeline(_) => ToolKind::KgTimeline,
            Self::KgStats(_) => ToolKind::KgStats,
            Self::Traverse(_) => ToolKind::Traverse,
            Self::FindTunnels(_) => ToolKind::FindTunnels,
            Self::GraphStats(_) => ToolKind::GraphStats,
            Self::Search(_) => ToolKind::Search,
            Self::CheckDuplicate(_) => ToolKind::CheckDuplicate,
            Self::AddDrawer(_) => ToolKind::AddDrawer,
            Self::DeleteDrawer(_) => ToolKind::DeleteDrawer,
            Self::UpdateDrawer(_) => ToolKind::UpdateDrawer,
            Self::BulkReplace(_) => ToolKind::BulkReplace,
            Self::Checkpoint(_) => ToolKind::Checkpoint,
            Self::DeleteBySource(_) => ToolKind::DeleteBySource,
            Self::Sync(_) => ToolKind::Sync,
            Self::Mine(_) => ToolKind::Mine,
            Self::PurgeExpired(_) => ToolKind::PurgeExpired,
            Self::Profile(_) => ToolKind::Profile,
            Self::Context(_) => ToolKind::Context,
            Self::Memory(_) => ToolKind::Memory,
            Self::Recall(_) => ToolKind::Recall,
            Self::DiaryWrite(_) => ToolKind::DiaryWrite,
            Self::DiaryRead(_) => ToolKind::DiaryRead,
            Self::ImportSessions(_) => ToolKind::ImportSessions,
            Self::ListRecent(_) => ToolKind::ListRecent,
            Self::Export(_) => ToolKind::Export,
            Self::ExportKg(_) => ToolKind::ExportKg,
            Self::Backup(_) => ToolKind::Backup,
            Self::Restore(_) => ToolKind::Restore,
            Self::Repair(_) => ToolKind::Repair,
            Self::Reconnect(_) => ToolKind::Reconnect,
            Self::WalLog(_) => ToolKind::WalLog,
            Self::CreateTunnel(_) => ToolKind::CreateTunnel,
            Self::ListTunnels(_) => ToolKind::ListTunnels,
            Self::DeleteTunnel(_) => ToolKind::DeleteTunnel,
            Self::FollowTunnels(_) => ToolKind::FollowTunnels,
            Self::GetDrawer(_) => ToolKind::GetDrawer,
            Self::ListDrawers(_) => ToolKind::ListDrawers,
            Self::Integrity(_) => ToolKind::Integrity,
            Self::ListHallways(_) => ToolKind::ListHallways,
            Self::DeleteHallway(_) => ToolKind::DeleteHallway,
        }
    }

    pub(crate) const fn is_mutating(&self) -> bool {
        self.kind().is_mutating()
    }

    pub(crate) const fn is_light(&self) -> bool {
        self.kind().is_light()
    }
}

// ── Server ────────────────────────────────────────────────────────────────────

pub struct Server<'a> {
    db: &'a Database,
    embedder: Option<Embedder>,
    light: bool,
}

impl<'a> Server<'a> {
    #[allow(dead_code)] // Used by tests and external callers expecting default full mode.
    pub fn new(db: &'a Database, embedder: Option<Embedder>) -> Self {
        Self::with_light(db, embedder, false)
    }

    pub fn with_light(db: &'a Database, embedder: Option<Embedder>, light: bool) -> Self {
        Self {
            db,
            embedder,
            light,
        }
    }

    pub fn run_stdio(&self) {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());

        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(response) = self.handle_message(trimmed) {
                let _ = out.write_all(response.as_bytes());
                let _ = out.write_all(b"\n");
                let _ = out.flush();
            }
        }
    }

    fn handle_message(&self, line: &str) -> Option<String> {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            return Some(jsonrpc_error("null", -32700, "Parse error"));
        };
        if !msg.is_object() {
            return None;
        }
        // Notifications have no "id" — do not respond.
        let id_str = json_value_to_id_str(msg.get("id")?);
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return Some(jsonrpc_error(
                &id_str,
                -32600,
                "Invalid Request: missing or non-string method",
            ));
        };
        if let Some(params) = msg.get("params") {
            if !params.is_object() {
                return Some(jsonrpc_error(
                    &id_str,
                    -32602,
                    "Invalid params: expected object",
                ));
            }
        }
        self.dispatch_jsonrpc(method, &id_str, msg.get("params"))
    }

    fn dispatch_jsonrpc(
        &self,
        method: &str,
        id_str: &str,
        params: Option<&Value>,
    ) -> Option<String> {
        match method {
            "initialize" => Some(format!(
                r#"{{"jsonrpc":"2.0","id":{id_str},"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"mempalace","version":"3.0.0"}}}}}}"#
            )),
            "initialized" | "notifications/initialized" => None,
            "tools/list" => {
                let tools = build_tools_list(self.light);
                let tools_str = serde_json::to_string(&tools).unwrap_or_else(|_| "[]".to_string());
                Some(format!(
                    r#"{{"jsonrpc":"2.0","id":{id_str},"result":{{"tools":{tools_str}}}}}"#
                ))
            }
            "tools/call" => {
                let empty = Value::Object(serde_json::Map::new());
                Some(self.format_tool_call_response(id_str, params.unwrap_or(&empty)))
            }
            _ => Some(jsonrpc_error(id_str, -32601, "Method not found")),
        }
    }

    fn format_tool_call_response(&self, id_str: &str, params: &Value) -> String {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let empty = Value::Object(serde_json::Map::new());
        let args = params.get("arguments").unwrap_or(&empty);
        let (text, is_err_field) = match self.execute_tool(name, args) {
            Ok(result_str) => (result_str, ""),
            Err(e) => (e.to_string(), r#","isError":true"#),
        };
        let text_escaped = serde_json::to_string(&text).unwrap_or_default();
        format!(
            r#"{{"jsonrpc":"2.0","id":{id_str},"result":{{"content":[{{"type":"text","text":{text_escaped}}}]{is_err_field}}}}}"#
        )
    }

    pub(crate) fn execute_tool(&self, name: &str, args: &Value) -> anyhow::Result<String> {
        let call = parse_tool_call(name, args)?;
        if self.light && !call.is_light() {
            return Err(anyhow::anyhow!(
                "ToolDisabledInLightMode: '{name}' is disabled in --light mode"
            ));
        }
        // Phase 28: writer lock is held only for the duration of a mutating
        // call, so resident servers never starve CLI writers (and vice versa).
        let _writer = if call.is_mutating() {
            match crate::lock::try_acquire(&self.db.dir) {
                Ok(g) => Some(g),
                Err(e) => {
                    return Ok(json!({"success": false, "error": e.to_string()}).to_string());
                }
            }
        } else {
            None
        };
        self.dispatch_tool(call)
    }

    fn dispatch_tool(&self, call: ToolCall) -> anyhow::Result<String> {
        match call {
            ToolCall::Status(_) => self.tool_status(),
            ToolCall::ListWings(_) => self.tool_list_wings(),
            ToolCall::ListRooms(a) => self.tool_list_rooms(&a),
            ToolCall::GetTaxonomy(_) => self.tool_get_taxonomy(),
            ToolCall::GetAaakSpec(_) => Ok(json!({"aaak_spec": AAAK_SPEC}).to_string()),
            ToolCall::KgQuery(a) => self.tool_kg_query(&a),
            ToolCall::KgAdd(a) => self.tool_kg_add(&a),
            ToolCall::KgInvalidate(a) => self.tool_kg_invalidate(&a),
            ToolCall::KgSupersede(a) => self.tool_kg_supersede(&a),
            ToolCall::KgTimeline(a) => self.tool_kg_timeline(&a),
            ToolCall::KgStats(_) => self.tool_kg_stats(),
            ToolCall::Traverse(a) => self.tool_traverse(&a),
            ToolCall::FindTunnels(a) => self.tool_find_tunnels(&a),
            ToolCall::GraphStats(_) => Ok(serde_json::to_string(&self.db.graph_stats()?)?),
            ToolCall::Search(a) => self.tool_search(&a),
            ToolCall::CheckDuplicate(a) => self.tool_check_duplicate(&a),
            ToolCall::AddDrawer(a) => self.tool_add_drawer(&a),
            ToolCall::DeleteDrawer(a) => self.tool_delete_drawer(&a),
            ToolCall::UpdateDrawer(a) => self.tool_update_drawer(&a),
            ToolCall::BulkReplace(a) => self.tool_bulk_replace(&a),
            ToolCall::Checkpoint(a) => self.tool_checkpoint(&a),
            ToolCall::DeleteBySource(a) => self.tool_delete_by_source(&a),
            ToolCall::Sync(a) => self.tool_sync(&a),
            ToolCall::Mine(a) => self.tool_mine(&a),
            ToolCall::PurgeExpired(a) => self.tool_purge_expired(&a),
            ToolCall::Profile(a) => self.tool_profile(&a),
            ToolCall::Context(a) => self.tool_context(&a),
            ToolCall::Memory(a) => self.tool_memory(a),
            ToolCall::Recall(a) => self.tool_recall(&a),
            ToolCall::DiaryWrite(a) => self.tool_diary_write(&a),
            ToolCall::DiaryRead(a) => self.tool_diary_read(&a),
            ToolCall::ImportSessions(a) => self.tool_import_sessions(&a),
            ToolCall::ListRecent(a) => self.tool_list_recent(&a),
            ToolCall::Export(a) => self.tool_export(&a),
            ToolCall::ExportKg(_) => Ok(serde_json::to_string(&self.db.export_kg()?)?),
            ToolCall::Backup(a) => self.tool_backup(&a),
            ToolCall::Restore(a) => self.tool_restore(&a),
            ToolCall::Repair(_) => self.tool_repair(),
            ToolCall::Reconnect(_) => self.tool_reconnect(),
            ToolCall::WalLog(a) => self.tool_wal_log(&a),
            ToolCall::CreateTunnel(a) => self.tool_create_tunnel(&a),
            ToolCall::ListTunnels(a) => self.tool_list_tunnels(&a),
            ToolCall::DeleteTunnel(a) => self.tool_delete_tunnel(&a),
            ToolCall::FollowTunnels(a) => self.tool_follow_tunnels(&a),
            ToolCall::GetDrawer(a) => {
                Ok(serde_json::to_string(&self.db.get_drawer(&a.drawer_id)?)?)
            }
            ToolCall::ListDrawers(a) => self.tool_list_drawers(&a),
            ToolCall::Integrity(_) => Ok(serde_json::to_string(&self.db.integrity_check()?)?),
            ToolCall::ListHallways(a) => self.tool_list_hallways(&a),
            ToolCall::DeleteHallway(a) => self.tool_delete_hallway(&a),
        }
    }

    // ── Overview / Profile / Context ──────────────────────────────────────────

    fn tool_status(&self) -> anyhow::Result<String> {
        let count = self.db.get_live_drawer_count();
        let wings = self.db.get_wing_counts()?;
        let rooms = self.db.get_room_counts(None)?;
        let health = self.db.vec0_health();
        let mut result = json!({
            "total_drawers": count,
            "wings": wings,
            "rooms": rooms,
            "protocol": PALACE_PROTOCOL,
            "aaak_dialect": AAAK_SPEC,
            "vector_health": health,
        });
        if self.db.vector_disabled {
            result["vector_disabled"] = json!(true);
            result["hint"] = json!("Run mempalace_repair to re-index and restore vector search");
        }
        Ok(serde_json::to_string(&result)?)
    }

    fn tool_list_wings(&self) -> anyhow::Result<String> {
        let wings = self.db.get_wing_counts()?;
        Ok(serde_json::to_string(&json!({"wings": wings}))?)
    }

    fn tool_list_rooms(&self, args: &OptionalWingArgs) -> anyhow::Result<String> {
        let wing_filter = args.wing.as_deref();
        let rooms = self.db.get_room_counts(wing_filter)?;
        Ok(serde_json::to_string(&json!({
            "wing": wing_filter.unwrap_or("all"),
            "rooms": rooms,
        }))?)
    }

    fn tool_get_taxonomy(&self) -> anyhow::Result<String> {
        let taxonomy = self.db.get_taxonomy()?;
        Ok(serde_json::to_string(&json!({"taxonomy": taxonomy}))?)
    }

    fn tool_profile(&self, args: &ProfileArgs) -> anyhow::Result<String> {
        let entity = args.entity.as_deref().unwrap_or("user");
        let dynamic_limit = args.dynamic_limit.unwrap_or(10).clamp(1, 50);
        let result = profile::profile_typed(self.db, entity, dynamic_limit)?;
        Ok(serde_json::to_string(&result)?)
    }

    fn tool_context(&self, args: &ContextArgs) -> anyhow::Result<String> {
        let entity = args.entity.as_deref().unwrap_or("user");
        let recent_limit = args.recent_limit.unwrap_or(5);
        let diary_limit = args.diary_limit.unwrap_or(3);
        let result = profile::context_typed(
            self.db,
            entity,
            args.agent_name.as_deref(),
            recent_limit,
            diary_limit,
        )?;
        Ok(serde_json::to_string(&result)?)
    }

    // ── Knowledge Graph ───────────────────────────────────────────────────────

    fn tool_kg_query(&self, args: &KgQueryArgs) -> anyhow::Result<String> {
        let kg = KnowledgeGraph::new(self.db);
        let as_of = validate::sanitize_iso_date(args.as_of.as_deref())?;
        let direction = args.direction.unwrap_or_default();
        let res = kg.query_entity_typed(&args.entity, as_of, direction)?;
        let count = res.facts.len();
        let mut result = json!({
            "entity": args.entity,
            "facts": res.facts,
            "count": count,
        });
        if let Some(d) = as_of {
            result["as_of"] = json!(d);
        }
        Ok(serde_json::to_string(&result)?)
    }

    fn tool_kg_add(&self, args: &KgAddArgs) -> anyhow::Result<String> {
        let kg = KnowledgeGraph::new(self.db);
        let valid_from = validate::sanitize_iso_date(args.valid_from.as_deref())?;
        let valid_to = validate::sanitize_iso_date(args.valid_to.as_deref())?;
        let triple_id = kg.add_triple_typed(AddTripleRequest {
            subject: &args.subject,
            predicate: &args.predicate,
            object: &args.object,
            valid_from,
            valid_to,
            source_closet: args.source_closet.as_deref(),
        })?;
        if args.source_file.is_some() || args.source_drawer_id.is_some() {
            kg.set_triple_provenance(
                &triple_id,
                args.source_file.as_deref(),
                args.source_drawer_id.as_deref(),
            )?;
        }
        self.db.log_audit(
            "kg_add",
            &json!({
                "subject": args.subject, "predicate": args.predicate,
                "object": args.object, "triple_id": triple_id,
            }),
        );
        let fact_str = format!(
            "{} \u{2192} {} \u{2192} {}",
            args.subject, args.predicate, args.object
        );
        Ok(serde_json::to_string(&json!({
            "success": true,
            "triple_id": triple_id,
            "fact": fact_str,
        }))?)
    }

    fn tool_kg_invalidate(&self, args: &KgInvalidateArgs) -> anyhow::Result<String> {
        let kg = KnowledgeGraph::new(self.db);
        let ended = validate::sanitize_iso_date(args.ended.as_deref())?;
        kg.invalidate(&args.subject, &args.predicate, &args.object, ended)?;
        self.db.log_audit(
            "kg_invalidate",
            &json!({
                "subject": args.subject, "predicate": args.predicate,
                "object": args.object, "ended": ended,
            }),
        );
        let fact_str = format!(
            "{} \u{2192} {} \u{2192} {}",
            args.subject, args.predicate, args.object
        );
        Ok(serde_json::to_string(&json!({
            "success": true,
            "fact": fact_str,
            "ended": ended.unwrap_or("today"),
        }))?)
    }

    fn tool_kg_supersede(&self, args: &KgSupersedeArgs) -> anyhow::Result<String> {
        let kg = KnowledgeGraph::new(self.db);
        let at = validate::sanitize_iso_date(args.at.as_deref())?;
        let result = kg.supersede_typed(SupersedeRequest {
            subject: &args.subject,
            predicate: &args.predicate,
            old_object: &args.old_object,
            new_object: &args.new_object,
            at,
        })?;
        self.db.log_audit(
            "kg_supersede",
            &json!({
                "subject": args.subject, "predicate": args.predicate,
                "old_object": args.old_object, "new_object": args.new_object, "at": at,
            }),
        );
        Ok(serde_json::to_string(&result)?)
    }

    fn tool_kg_timeline(&self, args: &KgTimelineArgs) -> anyhow::Result<String> {
        let kg = KnowledgeGraph::new(self.db);
        let entity = args.entity.as_deref();
        let limit = args
            .limit
            .or_else(|| if entity.is_some() { None } else { Some(100) });
        let offset = args.offset.unwrap_or(0);
        let page = kg.get_timeline_paged(entity, limit, offset)?;
        let count = page.facts.len();
        let mut out = json!({
            "entity": entity.unwrap_or("all"),
            "timeline": page.facts,
            "count": count,
            "total": page.total,
            "offset": page.offset,
            "has_more": page.has_more,
        });
        if let Some(lim) = page.limit {
            out["limit"] = json!(lim);
        }
        Ok(serde_json::to_string(&out)?)
    }

    fn tool_kg_stats(&self) -> anyhow::Result<String> {
        let kg = KnowledgeGraph::new(self.db);
        Ok(serde_json::to_string(&kg.get_stats_typed()?)?)
    }

    // ── Search / Recall / Memory ──────────────────────────────────────────────

    fn tool_search(&self, args: &SearchArgs) -> anyhow::Result<String> {
        let sanitized = validate::sanitize_search_query(&args.query);
        let wing = validate::sanitize_name(args.wing.as_deref(), "wing")?;
        let room = validate::sanitize_name(args.room.as_deref(), "room")?;
        let filed_after = validate::sanitize_iso_date(args.filed_after.as_deref())?;
        let filed_before = validate::sanitize_iso_date(args.filed_before.as_deref())?;
        let max_distance = args.max_distance.filter(|&d| d > 0.0);
        let query = SearchQuery {
            query: &sanitized.clean,
            limit: args.limit.unwrap_or(5),
            offset: args.offset.unwrap_or(0),
            wing,
            room,
            filed_after,
            filed_before,
            source_file: args.source_file.as_deref(),
            max_distance,
            sort_by: args.sort_by.unwrap_or_default(),
            include_expired: args.include_expired.unwrap_or(false),
        };
        let resp = self.db.search_typed(&query, self.embedder.as_ref())?;
        let mut results = serde_json::to_value(&resp)?;
        if sanitized.was_sanitized {
            if let Some(obj) = results.as_object_mut() {
                obj.insert("query_sanitized".into(), json!(true));
                obj.insert(
                    "sanitizer".into(),
                    json!({
                        "original_length": sanitized.original_length,
                        "clean_length": sanitized.clean_length,
                        "clean_query": sanitized.clean,
                    }),
                );
            }
        }
        Ok(serde_json::to_string(&results)?)
    }

    fn tool_check_duplicate(&self, args: &CheckDuplicateArgs) -> anyhow::Result<String> {
        let threshold = args.threshold.unwrap_or(0.9);
        let result = self
            .db
            .check_duplicate(&args.content, threshold, self.embedder.as_ref())?;
        Ok(serde_json::to_string(&result)?)
    }

    fn tool_memory(&self, action: MemoryAction) -> anyhow::Result<String> {
        match action {
            MemoryAction::Save {
                content,
                wing,
                room,
                expires_at,
            } => self.tool_memory_save(
                &content,
                wing.as_deref(),
                room.as_deref(),
                expires_at.as_deref(),
            ),
            MemoryAction::Forget { drawer_id } => self.tool_memory_forget(&drawer_id),
        }
    }

    fn tool_memory_save(
        &self,
        content_raw: &str,
        wing: Option<&str>,
        room: Option<&str>,
        expires_at: Option<&str>,
    ) -> anyhow::Result<String> {
        let content = validate::sanitize_content(content_raw)?;
        let wing = validate::sanitize_name(wing, "wing")?.unwrap_or("memory");
        let room = match validate::sanitize_name(room, "room")? {
            Some(r) => r.to_string(),
            None => memory_room_from_content(content),
        };
        let expires_at = parse_expires_at(expires_at)?;
        let drawer_id = self.db.add_drawer_ex(
            wing,
            &room,
            content,
            None,
            "mcp",
            self.embedder.as_ref(),
            expires_at,
        )?;
        self.db.log_audit(
            "memory_save",
            &json!({"drawer_id": drawer_id, "wing": wing, "room": room}),
        );
        Ok(serde_json::to_string(&json!({
            "success": true,
            "action": "save",
            "drawer_id": drawer_id,
            "wing": wing,
            "room": room,
        }))?)
    }

    fn tool_memory_forget(&self, drawer_id: &str) -> anyhow::Result<String> {
        match self.db.delete_drawer(drawer_id) {
            Ok(()) => {
                self.db
                    .log_audit("memory_forget", &json!({"drawer_id": drawer_id}));
                Ok(serde_json::to_string(&json!({
                    "success": true,
                    "action": "forget",
                    "drawer_id": drawer_id,
                }))?)
            }
            Err(e) if is_drawer_not_found(&e) => Ok(serde_json::to_string(&json!({
                "success": false,
                "error": format!("DrawerNotFound: {drawer_id}"),
            }))?),
            Err(e) => Err(e),
        }
    }

    fn tool_recall(&self, args: &RecallArgs) -> anyhow::Result<String> {
        if args.query.trim().is_empty() {
            return Err(anyhow::anyhow!("MissingRequiredArg: query"));
        }
        let limit = args.limit.unwrap_or(5).clamp(1, 50);
        let wing = validate::sanitize_name(args.wing.as_deref(), "wing")?;
        let room = validate::sanitize_name(args.room.as_deref(), "room")?;
        let sort_by = if self.embedder.is_some() {
            SortMode::Hybrid
        } else {
            SortMode::Relevance
        };
        let search = self.db.search_typed(
            &SearchQuery {
                query: &args.query,
                limit,
                wing,
                room,
                sort_by,
                ..Default::default()
            },
            self.embedder.as_ref(),
        )?;
        let profile_val = profile::profile_typed(self.db, "user", 10)?;
        Ok(serde_json::to_string(&json!({
            "success": true,
            "memories": search.results,
            "profile": profile_val,
            "query": args.query,
        }))?)
    }

    // ── Drawers ───────────────────────────────────────────────────────────────

    fn tool_add_drawer(&self, args: &AddDrawerArgs) -> anyhow::Result<String> {
        let wing = validate::sanitize_name_required(&args.wing, "wing")?;
        let room = validate::sanitize_name_required(&args.room, "room")?;
        let content = validate::sanitize_content(&args.content)?;
        let added_by = args.added_by.as_deref().unwrap_or("mcp");
        let expires_at = parse_expires_at(args.expires_at.as_deref())?;

        let dup = self
            .db
            .check_duplicate(content, 0.9, self.embedder.as_ref())?;
        if dup.is_duplicate {
            return Ok(serde_json::to_string(&json!({
                "success": false,
                "error": "Duplicate content detected",
                "matches": dup.matches,
            }))?);
        }

        let drawer_id = self.db.add_drawer_ex(
            wing,
            room,
            content,
            args.source_file.as_deref(),
            added_by,
            self.embedder.as_ref(),
            expires_at,
        )?;
        self.db.log_audit(
            "add_drawer",
            &json!({
                "wing": wing, "room": room, "content": content,
                "drawer_id": drawer_id, "added_by": added_by,
            }),
        );
        Ok(serde_json::to_string(&json!({
            "success": true,
            "drawer_id": drawer_id,
            "wing": wing,
            "room": room,
        }))?)
    }

    fn tool_delete_drawer(&self, args: &DrawerIdArgs) -> anyhow::Result<String> {
        match self.db.delete_drawer(&args.drawer_id) {
            Ok(()) => {
                self.db
                    .log_audit("delete_drawer", &json!({"drawer_id": args.drawer_id}));
                Ok(serde_json::to_string(&json!({
                    "success": true,
                    "drawer_id": args.drawer_id,
                }))?)
            }
            Err(e) if is_drawer_not_found(&e) => Ok(serde_json::to_string(&json!({
                "success": false,
                "error": format!("Drawer not found: {}", args.drawer_id),
            }))?),
            Err(e) => Err(e),
        }
    }

    fn tool_update_drawer(&self, args: &UpdateDrawerArgs) -> anyhow::Result<String> {
        let new_wing = args.wing.as_deref();
        let new_room = args.room.as_deref();
        match self.db.update_drawer(
            &args.drawer_id,
            &args.content,
            new_wing,
            new_room,
            self.embedder.as_ref(),
        ) {
            Ok(()) => {
                self.db.log_audit(
                    "update_drawer",
                    &json!({"drawer_id": args.drawer_id, "wing": new_wing, "room": new_room}),
                );
                Ok(serde_json::to_string(&json!({
                    "success": true,
                    "drawer_id": args.drawer_id,
                }))?)
            }
            Err(e) if is_drawer_not_found(&e) => Ok(serde_json::to_string(&json!({
                "success": false,
                "error": format!("Drawer not found: {}", args.drawer_id),
            }))?),
            Err(e) => Err(e),
        }
    }

    fn tool_bulk_replace(&self, args: &BulkReplaceArgs) -> anyhow::Result<String> {
        let wing = args.wing.as_deref();
        let count =
            self.db
                .bulk_replace(&args.find, &args.replace, wing, self.embedder.as_ref())?;
        self.db.log_audit(
            "bulk_replace",
            &json!({"find": args.find, "replace": args.replace, "wing": wing, "updated": count}),
        );
        Ok(serde_json::to_string(&json!({
            "success": true,
            "updated": count,
            "find": args.find,
            "replace": args.replace,
        }))?)
    }

    fn tool_checkpoint(&self, args: &CheckpointArgs) -> anyhow::Result<String> {
        let threshold = args.dedup_threshold.unwrap_or(0.9);
        let added_by = args.added_by.as_deref().unwrap_or("mcp");
        let cp = self
            .db
            .checkpoint(&args.items, threshold, added_by, self.embedder.as_ref());
        let diary_result = if let Some(diary) = &args.diary {
            let topic = diary.topic.as_deref().unwrap_or("general");
            let wing = format!("wing_{}", normalize_agent_name(&diary.agent_name));
            let full_content = format!("[{topic}] {}", diary.entry);
            let entry_id = self.db.add_drawer(
                &wing,
                "diary",
                &full_content,
                None,
                &diary.agent_name,
                self.embedder.as_ref(),
            )?;
            json!({"entry_id": entry_id, "agent": diary.agent_name, "topic": topic})
        } else {
            Value::Null
        };
        self.db.log_audit(
            "checkpoint",
            &json!({"added": cp.added.len(), "duplicates": cp.duplicates.len(), "errors": cp.errors.len()}),
        );
        Ok(serde_json::to_string(&json!({
            "success": true,
            "added": cp.added,
            "duplicates": cp.duplicates,
            "errors": cp.errors,
            "diary": diary_result,
        }))?)
    }

    fn tool_delete_by_source(&self, args: &DeleteBySourceArgs) -> anyhow::Result<String> {
        let dry_run = args.dry_run.unwrap_or(true);
        let result = self.db.delete_by_source(&args.source_file, dry_run)?;
        if !dry_run {
            self.db.log_audit(
                "delete_by_source",
                &json!({"source_file": args.source_file, "deleted": result.deleted}),
            );
        }
        Ok(serde_json::to_string(&result)?)
    }

    fn tool_purge_expired(&self, args: &PurgeExpiredArgs) -> anyhow::Result<String> {
        let dry_run = args.dry_run.unwrap_or(true);
        let result = self.db.purge_expired(dry_run)?;
        if !dry_run {
            self.db
                .log_audit("purge_expired", &json!({"purged": result.purged}));
        }
        Ok(serde_json::to_string(&result)?)
    }

    fn tool_list_recent(&self, args: &ListRecentArgs) -> anyhow::Result<String> {
        let limit = args.limit.unwrap_or(20).clamp(1, 100);
        let wing = validate::sanitize_name(args.wing.as_deref(), "wing")?;
        let since = validate::sanitize_iso_date(args.since.as_deref())?;
        let results = self.db.list_recent(limit, wing, since)?;
        Ok(serde_json::to_string(&results)?)
    }

    fn tool_list_drawers(&self, args: &ListDrawersArgs) -> anyhow::Result<String> {
        let wing = validate::sanitize_name(args.wing.as_deref(), "wing")?;
        let room = validate::sanitize_name(args.room.as_deref(), "room")?;
        let limit = args.limit.unwrap_or(20).clamp(1, 100);
        let offset = args.offset.unwrap_or(0);
        let since = validate::sanitize_iso_date(args.since.as_deref())?;
        let before = validate::sanitize_iso_date(args.before.as_deref())?;
        let include_expired = args.include_expired.unwrap_or(false);
        let result = self.db.list_drawers_range(
            wing,
            room,
            limit,
            offset,
            since,
            before,
            include_expired,
        )?;
        Ok(serde_json::to_string(&result)?)
    }

    // ── Graph / Tunnels / Hallways ────────────────────────────────────────────

    fn tool_traverse(&self, args: &TraverseArgs) -> anyhow::Result<String> {
        let max_hops = args.max_hops.unwrap_or(2);
        Ok(serde_json::to_string(
            &self.db.traverse(&args.start_room, max_hops)?,
        )?)
    }

    fn tool_find_tunnels(&self, args: &FindTunnelsArgs) -> anyhow::Result<String> {
        Ok(serde_json::to_string(&self.db.find_tunnels(
            args.wing_a.as_deref(),
            args.wing_b.as_deref(),
        )?)?)
    }

    fn tool_create_tunnel(&self, args: &CreateTunnelArgs) -> anyhow::Result<String> {
        let source_wing = validate::sanitize_name_required(&args.source_wing, "source_wing")?;
        let source_room = validate::sanitize_name_required(&args.source_room, "source_room")?;
        let target_wing = validate::sanitize_name_required(&args.target_wing, "target_wing")?;
        let target_room = validate::sanitize_name_required(&args.target_room, "target_room")?;
        let label = args.label.as_deref().unwrap_or("");
        let id = self.db.create_tunnel_ex(
            source_wing,
            source_room,
            target_wing,
            target_room,
            label,
            args.source_drawer_id.as_deref(),
            args.target_drawer_id.as_deref(),
        )?;
        Ok(serde_json::to_string(
            &json!({"success": true, "tunnel_id": id}),
        )?)
    }

    fn tool_list_tunnels(&self, args: &OptionalWingArgs) -> anyhow::Result<String> {
        let wing = validate::sanitize_name(args.wing.as_deref(), "wing")?;
        Ok(serde_json::to_string(&self.db.list_tunnels(wing)?)?)
    }

    fn tool_delete_tunnel(&self, args: &DeleteTunnelArgs) -> anyhow::Result<String> {
        self.db.delete_tunnel(&args.tunnel_id)?;
        Ok(serde_json::to_string(
            &json!({"success": true, "tunnel_id": args.tunnel_id}),
        )?)
    }

    fn tool_follow_tunnels(&self, args: &FollowTunnelsArgs) -> anyhow::Result<String> {
        let wing = validate::sanitize_name_required(&args.wing, "wing")?;
        let room = validate::sanitize_name_required(&args.room, "room")?;
        Ok(serde_json::to_string(&self.db.follow_tunnels(wing, room)?)?)
    }

    fn tool_list_hallways(&self, args: &OptionalWingArgs) -> anyhow::Result<String> {
        let wing = validate::sanitize_name(args.wing.as_deref(), "wing")?;
        Ok(serde_json::to_string(&hallways::list_hallways_typed(
            self.db, wing,
        )?)?)
    }

    fn tool_delete_hallway(&self, args: &DeleteHallwayArgs) -> anyhow::Result<String> {
        Ok(serde_json::to_string(&hallways::delete_hallway_typed(
            self.db,
            &args.hallway_id,
        )?)?)
    }

    // ── Diary / Import / Sync / Admin ─────────────────────────────────────────

    fn tool_diary_write(&self, args: &DiaryWriteArgs) -> anyhow::Result<String> {
        let topic = args.topic.as_deref().unwrap_or("general");
        let wing = format!("wing_{}", normalize_agent_name(&args.agent_name));
        let full_content = format!("[{topic}] {}", args.entry);
        let drawer_id = self.db.add_drawer(
            &wing,
            "diary",
            &full_content,
            None,
            &args.agent_name,
            self.embedder.as_ref(),
        )?;
        self.db.log_audit(
            "diary_write",
            &json!({"agent": args.agent_name, "topic": topic, "entry_id": drawer_id}),
        );
        Ok(serde_json::to_string(&json!({
            "success": true,
            "entry_id": drawer_id,
            "agent": args.agent_name,
            "topic": topic,
        }))?)
    }

    fn tool_diary_read(&self, args: &DiaryReadArgs) -> anyhow::Result<String> {
        let last_n = args.last_n.unwrap_or(10).clamp(1, 100);
        let wing = format!("wing_{}", normalize_agent_name(&args.agent_name));
        let data = self.db.get_diary_entries(&wing, last_n)?;
        Ok(serde_json::to_string(&json!({
            "agent": args.agent_name,
            "entries": data.entries,
            "total": data.total,
            "showing": data.showing,
        }))?)
    }

    fn tool_import_sessions(&self, args: &ImportSessionsArgs) -> anyhow::Result<String> {
        let source = args.source.unwrap_or(SessionSource::Auto);
        let full = args.full.unwrap_or(false);
        let mut paths = import_sessions::SourcePaths::resolve();
        if let Some(p) = args.oc_db_path.as_deref().filter(|p| !p.is_empty()) {
            paths.opencode_db = PathBuf::from(p);
            paths.zcode_db = PathBuf::from(p);
        }
        match source {
            SessionSource::Auto => {
                let results =
                    import_sessions::import_auto(self.db, &paths, self.embedder.as_ref(), full)?;
                let mut sources = serde_json::Map::new();
                for (name, n) in results {
                    sources.insert(name, json!({ "imported": n }));
                }
                Ok(serde_json::to_string(
                    &json!({"success": true, "sources": sources}),
                )?)
            }
            SessionSource::OpenCode
            | SessionSource::Codex
            | SessionSource::Grok
            | SessionSource::Zcode
            | SessionSource::Antigravity => {
                let (name, count) = import_sessions::import_one(
                    self.db,
                    source.as_str(),
                    &paths,
                    self.embedder.as_ref(),
                    full,
                )?;
                Ok(serde_json::to_string(
                    &json!({"success": true, "source": name, "imported": count}),
                )?)
            }
        }
    }

    fn tool_sync(&self, args: &SyncArgs) -> anyhow::Result<String> {
        let apply = args.apply.unwrap_or(false);
        let wing = validate::sanitize_name(args.wing.as_deref(), "wing")?;
        let result = self
            .db
            .sync_sources(apply, wing, args.project_dir.as_deref())?;
        if apply {
            self.db
                .log_audit("sync", &json!({"apply": true, "deleted": result.deleted}));
        }
        Ok(serde_json::to_string(&result)?)
    }

    fn tool_mine(&self, args: &MineArgs) -> anyhow::Result<String> {
        let limit = args.limit.unwrap_or(0);
        let dry_run = args.dry_run.unwrap_or(false);
        let imported = indexer::index_directory_with(
            self.db,
            &args.source,
            self.embedder.as_ref(),
            indexer::IndexOptions {
                wing: args.wing.as_deref(),
                limit,
                dry_run,
            },
        )?;
        self.db
            .log_audit("mine", &json!({"imported": imported, "dry_run": dry_run}));
        Ok(serde_json::to_string(&json!({
            "success": true,
            "imported": imported,
            "dry_run": dry_run,
        }))?)
    }

    fn tool_export(&self, args: &ExportArgs) -> anyhow::Result<String> {
        let wing = validate::sanitize_name(args.wing.as_deref(), "wing")?;
        let room = validate::sanitize_name(args.room.as_deref(), "room")?;
        let data = self.db.export_drawers(wing, room)?;
        Ok(serde_json::to_string(
            &json!({"success": true, "data": data}),
        )?)
    }

    fn tool_backup(&self, args: &BackupArgs) -> anyhow::Result<String> {
        let backup_path = self.db.backup(args.path.as_deref())?;
        Ok(serde_json::to_string(
            &json!({"success": true, "path": backup_path}),
        )?)
    }

    fn tool_restore(&self, args: &RestoreArgs) -> anyhow::Result<String> {
        self.db.restore(&args.path)?;
        Ok(serde_json::to_string(
            &json!({"success": true, "restored_from": args.path}),
        )?)
    }

    fn tool_repair(&self) -> anyhow::Result<String> {
        let emb = self
            .embedder
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Embedder required for repair"))?;
        let (total, embedded, _failed) = self.db.backfill_embeddings(emb)?;
        let health = self.db.vec0_health();
        Ok(serde_json::to_string(&json!({
            "success": true,
            "reindexed": embedded,
            "total": total,
            "vector_health": health,
        }))?)
    }

    fn tool_reconnect(&self) -> anyhow::Result<String> {
        let _ = self
            .db
            .conn
            .execute_batch("INSERT INTO drawers_fts(drawers_fts) VALUES('rebuild');");
        let health = self.db.vec0_health();
        Ok(serde_json::to_string(&json!({
            "success": true,
            "fts_rebuilt": true,
            "vector_health": health,
        }))?)
    }

    fn tool_wal_log(&self, args: &WalLogArgs) -> anyhow::Result<String> {
        let limit = args.limit.unwrap_or(20).clamp(1, 100);
        let entries = self.db.read_audit_log(limit);
        Ok(serde_json::to_string(&json!({
            "entries": entries,
            "count": entries.len(),
        }))?)
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn build_tools_list(light: bool) -> Vec<Value> {
    let Ok(tools) = serde_json::from_str::<Vec<Value>>(TOOLS_JSON) else {
        return Vec::new();
    };
    tools
        .into_iter()
        .filter_map(|mut tool| {
            let name = tool.get("name")?.as_str()?;
            let kind: ToolKind = serde_json::from_value(Value::String(name.to_string())).ok()?;
            if light && !kind.is_light() {
                return None;
            }
            if let Some(obj) = tool.as_object_mut() {
                obj.insert(
                    "annotations".to_string(),
                    json!({ "readOnlyHint": !kind.is_mutating() }),
                );
            }
            Some(tool)
        })
        .collect()
}

fn parse_tool_call(name: &str, args: &Value) -> anyhow::Result<ToolCall> {
    if serde_json::from_value::<ToolKind>(Value::String(name.to_string())).is_err() {
        return Err(anyhow::anyhow!("UnknownTool: {name}"));
    }
    let normalized_args = if args.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        args.clone()
    };
    serde_json::from_value::<ToolCall>(json!({
        "name": name,
        "arguments": normalized_args,
    }))
    .map_err(|e| map_tool_deser_error(name, &e))
}

fn map_tool_deser_error(name: &str, err: &serde_json::Error) -> anyhow::Error {
    let msg = err.to_string();
    if name == "mempalace_memory" && msg.contains("unknown variant") {
        return anyhow::anyhow!("InvalidAction: {msg}");
    }
    if msg.contains("missing field") {
        return anyhow::anyhow!("MissingRequiredArg: {msg}");
    }
    anyhow::anyhow!("InvalidArgs: {msg}")
}

fn is_drawer_not_found(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<PalaceError>(),
        Some(PalaceError::DrawerNotFound(_))
    )
}

fn jsonrpc_error(id_str: &str, code: i32, message: &str) -> String {
    let msg_escaped = serde_json::to_string(message).unwrap_or_else(|_| r#""Error""#.to_string());
    format!(
        r#"{{"jsonrpc":"2.0","id":{id_str},"error":{{"code":{code},"message":{msg_escaped}}}}}"#
    )
}

fn memory_room_from_content(content: &str) -> String {
    let words: Vec<&str> = content.split_whitespace().take(6).collect();
    let slug = crate::import_sessions::slugify(&words.join(" "));
    if slug.is_empty() {
        "general".to_string()
    } else {
        slug
    }
}

fn parse_expires_at(val: Option<&str>) -> anyhow::Result<Option<&str>> {
    let Some(s) = val.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let cleaned = s.trim_end_matches('Z');
    match validate::sanitize_iso_date(Some(cleaned)) {
        Ok(Some(_)) => Ok(Some(s)),
        Ok(None) => Ok(None),
        Err(_) => Err(anyhow::anyhow!(
            "InvalidExpiresAt: expected ISO datetime (YYYY-MM-DD[THH:MM:SS])"
        )),
    }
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

fn json_value_to_id_str(val: &Value) -> String {
    match val {
        Value::Null | Value::Array(_) | Value::Object(_) => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "null".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tools_json_contains_kg_supersede() {
        assert!(TOOLS_JSON.contains("mempalace_kg_supersede"));
        assert!(TOOLS_JSON.contains("old_object"));
        assert!(TOOLS_JSON.contains("new_object"));
    }

    #[test]
    fn test_tools_json_contains_write_path_tools() {
        assert!(TOOLS_JSON.contains("mempalace_checkpoint"));
        assert!(TOOLS_JSON.contains("mempalace_delete_by_source"));
        assert!(TOOLS_JSON.contains("mempalace_sync"));
        assert!(TOOLS_JSON.contains("mempalace_mine"));
        assert!(TOOLS_JSON.contains("source_drawer_id"));
        assert!(TOOLS_JSON.contains("mempalace_list_hallways"));
        assert!(TOOLS_JSON.contains("mempalace_delete_hallway"));
        assert!(TOOLS_JSON.contains("mempalace_purge_expired"));
        assert!(TOOLS_JSON.contains("include_expired"));
        assert!(TOOLS_JSON.contains("expires_at"));
        assert!(TOOLS_JSON.contains("mempalace_profile"));
        assert!(TOOLS_JSON.contains("mempalace_context"));
        assert!(TOOLS_JSON.contains("dynamic_limit"));
    }

    #[test]
    fn test_mcp_profile_schema_exists() {
        assert!(TOOLS_JSON.contains("\"mempalace_profile\""));
        assert!(TOOLS_JSON.contains("dynamic_limit"));
        assert!(TOOLS_JSON.contains("\"mempalace_context\""));
    }

    // ── Phase 28: per-operation writer locking ─────────────────────────────────

    #[test]
    fn test_mutating_tools_list_sanity() {
        let tools: Vec<Value> = serde_json::from_str(TOOLS_JSON).unwrap();
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            let kind: ToolKind = serde_json::from_value(Value::String(name.to_string()))
                .unwrap_or_else(|e| panic!("TOOLS_JSON contains unknown tool {name}: {e}"));
            let _ = kind.is_mutating();
        }
        // Read-only tools must never be classified as mutating.
        for ro in [
            "mempalace_search",
            "mempalace_recall",
            "mempalace_context",
            "mempalace_profile",
            "mempalace_status",
            "mempalace_list_drawers",
            "mempalace_export",
            "mempalace_get_drawer",
        ] {
            let kind: ToolKind = serde_json::from_value(Value::String(ro.to_string())).unwrap();
            assert!(!kind.is_mutating(), "{ro} is read-only but marked mutating");
        }
    }

    #[test]
    fn test_mutation_releases_lock_after_call() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().to_str().unwrap();
        let db = Database::open(p).unwrap();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool(
                "mempalace_add_drawer",
                &json!({"wing": "w", "room": "r", "content": "lock release check"}),
            )
            .unwrap();
        assert!(raw.contains("\"success\":true"));
        // The guard must be dropped once the call returns.
        crate::lock::try_acquire(p).expect("writer lock should be free after mutation");
    }

    #[test]
    fn test_read_tool_works_while_writer_holds_lock() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().to_str().unwrap();
        let db = Database::open(p).unwrap();
        let server = Server::new(&db, None);
        let _external = crate::lock::try_acquire(p).unwrap();
        let raw = server
            .execute_tool("mempalace_search", &json!({"query": "anything"}))
            .unwrap();
        assert!(raw.contains("\"results\""), "search should answer normally");
        assert!(
            !raw.contains("PalaceLocked"),
            "reads must not hit the writer lock"
        );
    }

    #[test]
    fn test_mutating_tool_reports_palace_locked_when_busy() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().to_str().unwrap();
        let db = Database::open(p).unwrap();
        let server = Server::new(&db, None);
        let _external = crate::lock::try_acquire(p).unwrap();
        let raw = server
            .execute_tool(
                "mempalace_add_drawer",
                &json!({"wing": "w", "room": "r", "content": "should fail cleanly"}),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["success"], json!(false));
        let err = v["error"].as_str().unwrap_or_default();
        assert!(err.contains("PalaceLocked"), "got: {err}");
    }

    #[test]
    fn test_mcp_profile_roundtrip() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open(dir.path().to_str().unwrap()).unwrap();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(AddTripleRequest {
            subject: "user",
            predicate: "uses",
            object: "vim",
            valid_from: None,
            valid_to: None,
            source_closet: None,
        })
        .unwrap();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool("mempalace_profile", &json!({"entity": "user"}))
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["success"], json!(true));
        assert_eq!(v["static"].as_array().unwrap().len(), 1);
        let ctx_raw = server
            .execute_tool("mempalace_context", &json!({"entity": "user"}))
            .unwrap();
        let ctx: Value = serde_json::from_str(&ctx_raw).unwrap();
        assert_eq!(ctx["success"], json!(true));
        assert!(ctx.get("profile").is_some());
        assert!(ctx.get("recent_drawers").is_some());
        assert!(ctx.get("diary_tail").is_some());
    }

    #[test]
    fn test_add_drawer_rejects_malformed_expires_at() {
        let err = parse_expires_at(Some("yesterday")).unwrap_err().to_string();
        assert!(err.starts_with("InvalidExpiresAt"), "{err}");
        assert!(parse_expires_at(Some("2027-01-01T00:00:00Z")).is_ok());
        assert!(parse_expires_at(None).unwrap().is_none());
    }

    fn server_db() -> (tempfile::TempDir, Database) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open(dir.path().to_str().unwrap()).unwrap();
        (dir, db)
    }

    #[test]
    fn test_memory_save_creates_drawer_with_defaults() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool(
                "mempalace_memory",
                &json!({"action": "save", "content": "prefers dark mode always"}),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["success"], json!(true));
        assert_eq!(v["wing"], "memory");
        assert!(v["drawer_id"].as_str().unwrap().contains("memory"));
        let room = v["room"].as_str().unwrap();
        assert!(room.contains("prefers") || room.contains("dark"));
    }

    #[test]
    fn test_memory_save_honors_wing_room_overrides() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool(
                "mempalace_memory",
                &json!({
                    "action": "save",
                    "content": "override me",
                    "wing": "customwing",
                    "room": "customroom"
                }),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["wing"], "customwing");
        assert_eq!(v["room"], "customroom");
    }

    #[test]
    fn test_memory_save_honors_expires_at() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool(
                "mempalace_memory",
                &json!({
                    "action": "save",
                    "content": "ttl fact unique",
                    "expires_at": "2027-01-01T00:00:00Z"
                }),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        let id = v["drawer_id"].as_str().unwrap();
        let exp: String = db
            .conn
            .query_row("SELECT expires_at FROM drawers WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(exp.starts_with("2027-01-01"), "{exp}");
    }

    #[test]
    fn test_memory_forget_deletes_drawer() {
        let (_dir, db) = server_db();
        let id = db
            .add_drawer("w", "r", "to forget", None, "t", None)
            .unwrap();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool(
                "mempalace_memory",
                &json!({"action": "forget", "drawer_id": id}),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["success"], json!(true));
        assert!(db.get_drawer(&id).is_err());
    }

    #[test]
    fn test_memory_forget_unknown_id_errors() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool(
                "mempalace_memory",
                &json!({"action": "forget", "drawer_id": "missing"}),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["success"], json!(false));
        assert!(v["error"].as_str().unwrap().contains("DrawerNotFound"));
    }

    #[test]
    fn test_memory_save_without_content_errors() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        let err = server
            .execute_tool("mempalace_memory", &json!({"action": "save"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("content"), "{err}");
    }

    #[test]
    fn test_memory_invalid_action_errors() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        let err = server
            .execute_tool("mempalace_memory", &json!({"action": "dance"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("InvalidAction"), "{err}");
    }

    #[test]
    fn test_recall_returns_memories_and_profile() {
        let (_dir, db) = server_db();
        db.add_drawer("w", "r", "switch to graphql unique", None, "t", None)
            .unwrap();
        let kg = KnowledgeGraph::new(&db);
        kg.add_triple_typed(AddTripleRequest {
            subject: "user",
            predicate: "uses",
            object: "vim",
            valid_from: None,
            valid_to: None,
            source_closet: None,
        })
        .unwrap();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool("mempalace_recall", &json!({"query": "graphql unique"}))
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["success"], json!(true));
        assert!(!v["memories"].as_array().unwrap().is_empty());
        assert_eq!(v["profile"]["static"].as_array().unwrap().len(), 1);
        assert_eq!(v["query"], "graphql unique");
    }

    #[test]
    fn test_recall_respects_limit() {
        let (_dir, db) = server_db();
        db.add_drawer("w", "r1", "recalltoken one", None, "t", None)
            .unwrap();
        db.add_drawer("w", "r2", "recalltoken two", None, "t", None)
            .unwrap();
        db.add_drawer("w", "r3", "recalltoken three", None, "t", None)
            .unwrap();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool(
                "mempalace_recall",
                &json!({"query": "recalltoken", "limit": 1}),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["memories"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_recall_empty_query_errors() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        assert!(server
            .execute_tool("mempalace_recall", &json!({"query": ""}))
            .is_err());
        assert!(server.execute_tool("mempalace_recall", &json!({})).is_err());
    }

    #[test]
    fn test_recall_works_on_empty_palace() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        let raw = server
            .execute_tool("mempalace_recall", &json!({"query": "anything"}))
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["success"], json!(true));
        assert!(v["memories"].as_array().unwrap().is_empty());
        assert!(v["profile"]["static"].as_array().unwrap().is_empty());
        assert!(v["profile"]["dynamic"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_tools_json_contains_verb_layer() {
        assert!(TOOLS_JSON.contains("\"mempalace_memory\""));
        assert!(TOOLS_JSON.contains("\"mempalace_recall\""));
        assert!(TOOLS_JSON.contains(
            "Call automatically whenever the user shares a durable fact, preference, or decision."
        ));
        assert!(TOOLS_JSON.contains(
            "Search memory. Always call before answering questions about the user, past work, or prior decisions."
        ));
    }

    // ── Phase 31: ToolCall discriminated union, readOnlyHint, --light, JSON-RPC ──

    fn sample_args_for_tool(name: &str) -> Value {
        match name {
            "mempalace_kg_query" => json!({"entity": "Alice"}),
            "mempalace_kg_add" => json!({"subject": "A", "predicate": "p", "object": "B"}),
            "mempalace_kg_invalidate" => json!({"subject": "A", "predicate": "p", "object": "B"}),
            "mempalace_kg_supersede" => {
                json!({"subject": "A", "predicate": "p", "old_object": "B", "new_object": "C"})
            }
            "mempalace_traverse" => json!({"start_room": "r"}),
            "mempalace_search" | "mempalace_recall" => json!({"query": "hello"}),
            "mempalace_check_duplicate" => json!({"content": "hello"}),
            "mempalace_add_drawer" => json!({"wing": "w", "room": "r", "content": "c"}),
            "mempalace_delete_drawer" | "mempalace_get_drawer" => json!({"drawer_id": "d1"}),
            "mempalace_update_drawer" => json!({"drawer_id": "d1", "content": "new"}),
            "mempalace_bulk_replace" => json!({"find": "a", "replace": "b"}),
            "mempalace_checkpoint" => json!({"items": []}),
            "mempalace_delete_by_source" => json!({"source_file": "a.rs"}),
            "mempalace_mine" => json!({"source": "/tmp"}),
            "mempalace_memory" => json!({"action": "save", "content": "hello"}),
            "mempalace_diary_write" => json!({"agent_name": "bot", "entry": "hi"}),
            "mempalace_diary_read" => json!({"agent_name": "bot"}),
            "mempalace_restore" => json!({"path": "/tmp/x.db"}),
            "mempalace_create_tunnel" => json!({
                "source_wing": "w1", "source_room": "r1",
                "target_wing": "w2", "target_room": "r2"
            }),
            "mempalace_delete_tunnel" => json!({"tunnel_id": "t1"}),
            "mempalace_follow_tunnels" => json!({"wing": "w1", "room": "r1"}),
            "mempalace_delete_hallway" => json!({"hallway_id": "h1"}),
            _ => json!({}),
        }
    }

    #[test]
    fn tool_call_deserializes_all_49_tools() {
        let tools: Vec<Value> = serde_json::from_str(TOOLS_JSON).unwrap();
        assert_eq!(tools.len(), 49, "expected 49 tools in TOOLS_JSON");
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            let args = sample_args_for_tool(name);
            let call: ToolCall = serde_json::from_value(json!({"name": name, "arguments": args}))
                .unwrap_or_else(|e| panic!("failed to deserialize ToolCall for {name}: {e}"));
            let _ = call.is_mutating();
            let _ = call.is_light();
        }
    }

    #[test]
    fn tool_call_is_mutating_matches_annotations() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        let resp_str = server
            .handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .unwrap();
        let resp: Value = serde_json::from_str(&resp_str).unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 49);
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            let read_only = tool["annotations"]["readOnlyHint"]
                .as_bool()
                .unwrap_or_else(|| panic!("{name} missing annotations.readOnlyHint"));
            let args = sample_args_for_tool(name);
            let call: ToolCall =
                serde_json::from_value(json!({"name": name, "arguments": args})).unwrap();
            assert_eq!(
                !call.is_mutating(),
                read_only,
                "readOnlyHint mismatch for {name}"
            );
        }
    }

    #[test]
    fn tool_call_memory_action_enum() {
        let save: ToolCall = serde_json::from_value(json!({
            "name": "mempalace_memory",
            "arguments": {"action": "save", "content": "likes rust"}
        }))
        .unwrap();
        assert!(matches!(save, ToolCall::Memory(MemoryAction::Save { .. })));
        let forget: ToolCall = serde_json::from_value(json!({
            "name": "mempalace_memory",
            "arguments": {"action": "forget", "drawer_id": "d1"}
        }))
        .unwrap();
        assert!(matches!(
            forget,
            ToolCall::Memory(MemoryAction::Forget { .. })
        ));
    }

    #[test]
    fn tools_list_emits_readonly_hint() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        let resp_str = server
            .handle_message(r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#)
            .unwrap();
        let resp: Value = serde_json::from_str(&resp_str).unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 49);
        let find_ro = |name: &str| -> bool {
            tools
                .iter()
                .find(|t| t["name"].as_str() == Some(name))
                .unwrap()["annotations"]["readOnlyHint"]
                .as_bool()
                .unwrap()
        };
        assert!(find_ro("mempalace_search"));
        assert!(find_ro("mempalace_status"));
        assert!(!find_ro("mempalace_add_drawer"));
        assert!(!find_ro("mempalace_memory"));
    }

    #[test]
    fn light_mode_exposes_four_tools_and_blocks_others() {
        let (_dir, db) = server_db();
        let server = Server::with_light(&db, None, true);
        let resp_str = server
            .handle_message(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        let resp: Value = serde_json::from_str(&resp_str).unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec![
                "mempalace_context",
                "mempalace_memory",
                "mempalace_recall",
                "mempalace_status",
            ]
        );
        assert!(server.execute_tool("mempalace_status", &json!({})).is_ok());
        let err = server
            .execute_tool("mempalace_search", &json!({"query": "x"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("ToolDisabledInLightMode"), "{err}");
    }

    #[test]
    fn malformed_jsonrpc_with_id_returns_error_envelope() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);

        let r1 = server
            .handle_message(r#"{"jsonrpc":"2.0","id":10}"#)
            .expect("must not drop request with id");
        let v1: Value = serde_json::from_str(&r1).unwrap();
        assert_eq!(v1["id"], json!(10));
        assert_eq!(v1["error"]["code"], json!(-32600));

        let r2 = server
            .handle_message(r#"{"jsonrpc":"2.0","id":11,"method":123}"#)
            .expect("must not drop request with id");
        let v2: Value = serde_json::from_str(&r2).unwrap();
        assert_eq!(v2["id"], json!(11));
        assert_eq!(v2["error"]["code"], json!(-32600));

        let r3 = server
            .handle_message(r#"{"jsonrpc":"2.0","id":12,"method":"tools/list","params":[1,2]}"#)
            .expect("must not drop request with id");
        let v3: Value = serde_json::from_str(&r3).unwrap();
        assert_eq!(v3["id"], json!(12));
        assert_eq!(v3["error"]["code"], json!(-32602));

        let r4 = server
            .handle_message(r#"{"jsonrpc":"2.0","id":13,"method":"no/such"}"#)
            .expect("must respond with -32601");
        let v4: Value = serde_json::from_str(&r4).unwrap();
        assert_eq!(v4["id"], json!(13));
        assert_eq!(v4["error"]["code"], json!(-32601));

        assert!(server
            .handle_message(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
    }

    #[test]
    fn kg_timeline_pagination_and_audit_log_are_wired() {
        let (_dir, db) = server_db();
        let server = Server::new(&db, None);
        for obj in ["v1", "v2", "v3"] {
            server
                .execute_tool(
                    "mempalace_kg_add",
                    &json!({"subject": "Alice", "predicate": "uses", "object": obj}),
                )
                .unwrap();
        }
        let raw = server
            .execute_tool(
                "mempalace_kg_timeline",
                &json!({"entity": "Alice", "limit": 2, "offset": 1}),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["count"], json!(2));
        assert_eq!(v["total"], json!(3));
        assert_eq!(v["offset"], json!(1));
        assert_eq!(v["has_more"], json!(false));

        let wal_raw = server
            .execute_tool("mempalace_wal_log", &json!({"limit": 10}))
            .unwrap();
        let wal: Value = serde_json::from_str(&wal_raw).unwrap();
        assert_eq!(wal["count"], json!(3));
    }
}
