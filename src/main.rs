mod audit_export;
mod db;
mod embed;
mod hallways;
mod import_palace;
mod import_sessions;
mod indexer;
mod knowledge_graph;
mod lock;
mod log;
mod mcp;
mod profile;
mod validate;
mod wal;

use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use rusqlite::ffi::sqlite3_auto_extension;
use sqlite_vec::sqlite3_vec_init;

use crate::log::log;

#[allow(unsafe_code)] // FFI: sqlite3_auto_extension registers the bundled sqlite-vec C entry point
fn register_sqlite_vec() {
    unsafe {
        sqlite3_auto_extension(Some(std::mem::transmute::<
            *const (),
            unsafe extern "C" fn(
                *mut rusqlite::ffi::sqlite3,
                *mut *mut i8,
                *const rusqlite::ffi::sqlite3_api_routines,
            ) -> i32,
        >(sqlite3_vec_init as *const ())));
    }
}

fn get_palace_dir() -> String {
    std::env::var("MEMPALACE_PALACE_PATH").unwrap_or_else(|_| {
        format!(
            "{}/.local/share/mempalace",
            std::env::var("HOME").unwrap_or_default()
        )
    })
}

/// CLI argument error that exits with code 2 (usage/flag error).
#[derive(Debug)]
struct BadArgs {
    message: String,
    show_usage: bool,
}

impl fmt::Display for BadArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BadArgs {}

/// What the process should do, derived from `argv[1]`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cli {
    Serve { light: bool },
    Help,
    Version,
    Info,
    Index,
    IndexSessions,
    Search,
    ImportPalace,
    Reindex,
    Audit { json: bool },
    Export { dir: String },
}

fn parse_audit_args(rest: &[String]) -> std::result::Result<Cli, String> {
    match rest {
        [] => Ok(Cli::Audit { json: false }),
        [flag] if flag == "--json" => Ok(Cli::Audit { json: true }),
        [extra, ..] => Err(format!("unknown option: {extra}")),
    }
}

fn parse_export_args(rest: &[String]) -> std::result::Result<Cli, String> {
    match rest {
        [] => Err("Usage: mempalace-mcp export <dir>".to_string()),
        [flag, ..] if flag.starts_with('-') => Err(format!("unknown option: {flag}")),
        [dir] => Ok(Cli::Export { dir: dir.clone() }),
        [_, extra, ..] => Err(format!("unexpected argument: {extra}")),
    }
}

/// Map `argv` to a CLI action.
///
/// `Serve` is returned only when no subcommand (or `--light`) is given. Any
/// unknown flag or command is an error, so a typo can never silently start the
/// stdio server and look like a hang.
fn parse_command(args: &[String]) -> std::result::Result<Cli, String> {
    let subcommand = args.get(1).map_or("", String::as_str);
    let rest = args.get(2..).unwrap_or(&[]);
    let cli = match subcommand {
        "" => Cli::Serve { light: false },
        "--light" => {
            if let Some(extra) = rest.first() {
                return Err(format!("unknown option: {extra}"));
            }
            Cli::Serve { light: true }
        }
        "-h" | "--help" | "-help" | "help" => Cli::Help,
        "-V" | "--version" => Cli::Version,
        "--info" | "info" => Cli::Info,
        "index" => Cli::Index,
        "index-sessions" => Cli::IndexSessions,
        "search" => Cli::Search,
        "import-palace" => Cli::ImportPalace,
        "reindex" => Cli::Reindex,
        "audit" => return parse_audit_args(rest),
        "export" => return parse_export_args(rest),
        other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
        other => return Err(format!("unknown command: {other}")),
    };
    Ok(cli)
}

fn usage() -> String {
    "\
MemPalace — local memory palace for agents (MCP stdio server + CLI)

Usage:
  mempalace-mcp [--light]
      Run the MCP stdio server (default when no subcommand is given).
      --light exposes the 4-tool core subset (memory, recall, context, status).

  mempalace-mcp <command> [options]

Commands:
  info                  Show palace path and drawer count (alias: --info)
  search <query>        Hybrid search from the terminal
                        [--limit N] [--wing W] [--room R] [--source FILE]
  index <directory>     Index a directory into the palace
  index-sessions        Import coding-session transcripts
                        [--source auto|opencode|codex|grok|zcode|antigravity]
                        [--db <path>] [--full]
  import-palace <db>    Import an existing palace database
  reindex               Backfill missing vector embeddings
  audit [--json]        Audit palace health across all layers
  export <dir>          Export live drawers as Markdown files

Options:
  --light               Start MCP stdio server in 4-tool light mode
  -h, -help, --help     Show this help and exit
  -V, --version         Show version and exit

Environment:
  MEMPALACE_PALACE_PATH Palace directory
                        (default: $HOME/.local/share/mempalace)
"
    .to_string()
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mempalace-mcp: {err:#}");
            if let Some(bad) = err.downcast_ref::<BadArgs>() {
                if bad.show_usage {
                    eprintln!();
                    eprint!("{}", usage());
                }
                return ExitCode::from(2);
            }
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    // Register sqlite-vec BEFORE any connection is opened.
    register_sqlite_vec();

    let args: Vec<String> = std::env::args().collect();
    let command = parse_command(&args).map_err(|message| BadArgs {
        message,
        show_usage: true,
    })?;

    match command {
        Cli::Help => print!("{}", usage()),
        Cli::Version => println!("mempalace-mcp {}", env!("CARGO_PKG_VERSION")),
        Cli::Info => cmd_info()?,
        Cli::Index => cmd_index(&args)?,
        Cli::IndexSessions => cmd_index_sessions(&args)?,
        Cli::Search => cmd_search(&args)?,
        Cli::ImportPalace => cmd_import_palace(&args)?,
        Cli::Reindex => cmd_reindex()?,
        Cli::Audit { json } => cmd_audit(json)?,
        Cli::Export { dir } => cmd_export(&dir)?,
        Cli::Serve { light } => cmd_serve(light)?,
    }
    Ok(())
}

fn open_palace() -> Result<(String, db::Database)> {
    let dir = get_palace_dir();
    let db = db::Database::open(&dir).context("failed to open palace database")?;
    Ok((dir, db))
}

fn flag_value(args: &[String], flag: &str) -> Result<Option<String>> {
    let Some(pos) = args.iter().position(|a| a == flag) else {
        return Ok(None);
    };
    let value = args
        .get(pos + 1)
        .with_context(|| format!("{flag} requires a value"))?;
    Ok(Some(value.clone()))
}

fn cmd_info() -> Result<()> {
    let (dir, db) = open_palace()?;
    let count = db.get_drawer_count();
    println!("MemPalace v{} (Rust)", env!("CARGO_PKG_VERSION"));
    println!("Palace dir: {dir}");
    println!("Total drawers: {count}");
    Ok(())
}

fn cmd_index(args: &[String]) -> Result<()> {
    let _writer_guard = lock::try_acquire(&get_palace_dir())?;
    let target_dir = args.get(2).context("Usage: mempalace index <directory>")?;
    let (_, db) = open_palace()?;
    let embedder = embed::try_load_embedder();
    log!("info", "Indexing: {target_dir}");
    let count =
        indexer::index_directory(&db, target_dir, embedder.as_ref()).context("indexing failed")?;
    println!("Indexed {count} files");
    Ok(())
}

fn cmd_index_sessions(args: &[String]) -> Result<()> {
    let _writer_guard = lock::try_acquire(&get_palace_dir())?;
    let source_raw = flag_value(args, "--source")?;
    let source = import_sessions::normalize_source_arg(source_raw.as_deref())
        .context("invalid --source value")?;
    let full = args.iter().any(|a| a == "--full");
    let mut paths = import_sessions::SourcePaths::resolve();
    if let Some(db_path) = flag_value(args, "--db")? {
        paths.opencode_db = PathBuf::from(&db_path);
        paths.zcode_db = PathBuf::from(db_path);
    }

    let (_, db) = open_palace()?;
    let embedder = embed::try_load_embedder();
    if source == "auto" {
        let results = import_sessions::import_auto(&db, &paths, embedder.as_ref(), full)
            .context("session import failed")?;
        let total: usize = results.iter().map(|(_, n)| n).sum();
        for (name, n) in &results {
            println!("  {name}: {n} sessions");
        }
        println!("Imported {total} sessions (auto)");
    } else {
        let (_, count) = import_sessions::import_one(&db, &source, &paths, embedder.as_ref(), full)
            .context("session import failed")?;
        println!("Imported {count} sessions from {source}");
    }
    Ok(())
}

fn cmd_search(args: &[String]) -> Result<()> {
    let opts = parse_search_args(&args[2..]).map_err(|message| BadArgs {
        message,
        show_usage: false,
    })?;
    let (_, db) = open_palace()?;
    let embedder = embed::try_load_embedder();
    run_search(&db, &opts, embedder.as_ref()).context("search failed")
}

fn cmd_import_palace(args: &[String]) -> Result<()> {
    let _writer_guard = lock::try_acquire(&get_palace_dir())?;
    let source_path = args
        .get(2)
        .context("Usage: mempalace import-palace <source_palace.db>")?;
    let (_, db) = open_palace()?;
    log!("info", "Importing palace from: {source_path}");
    let (drawers, triples) =
        import_palace::import_palace(&db, source_path).context("palace import failed")?;
    println!("Imported {drawers} drawers, {triples} triples");
    Ok(())
}

fn cmd_reindex() -> Result<()> {
    let _writer_guard = lock::try_acquire(&get_palace_dir())?;
    let (_, db) = open_palace()?;
    let Some(embedder) = embed::try_load_embedder() else {
        log!("error", "no embedder found — cannot reindex");
        bail!("no embedder found — cannot reindex");
    };
    log!("info", "Backfilling embeddings...");
    let (total, written, failed) = db
        .backfill_embeddings(&embedder)
        .context("backfill failed")?;
    println!("Backfill complete: {written}/{total} embedded, {failed} failed");
    Ok(())
}

fn cmd_audit(json: bool) -> Result<()> {
    let (_, db) = open_palace()?;
    let report = audit_export::audit_palace(&db).context("audit failed")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", audit_export::format_audit_text(&report));
    }
    Ok(())
}

fn cmd_export(dir: &str) -> Result<()> {
    let (_, db) = open_palace()?;
    let summary =
        audit_export::export_markdown(&db, std::path::Path::new(dir)).context("export failed")?;
    println!(
        "Exported {} drawers to {} file(s) in {dir}",
        summary.drawers_exported, summary.files_written
    );
    Ok(())
}

fn cmd_serve(light: bool) -> Result<()> {
    let (_, db) = open_palace()?;
    let embedder = embed::try_load_embedder();
    if light {
        log!("info", "Starting MCP stdio server (--light)");
    }
    let server = mcp::Server::with_light(&db, embedder, light);
    server.run_stdio();
    Ok(())
}

// ── CLI search (Phase 27) ─────────────────────────────────────────────────────

pub struct SearchOpts {
    pub query: String,
    pub limit: usize,
    pub wing: Option<String>,
    pub room: Option<String>,
    pub source_file: Option<String>,
}

/// Parse `search` subcommand flags. Query is the first positional arg.
fn parse_search_args(args: &[String]) -> std::result::Result<SearchOpts, String> {
    let mut query: Option<String> = None;
    let mut limit = 5usize;
    let mut wing = None;
    let mut room = None;
    let mut source_file = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--limit" => {
                i += 1;
                limit = args
                    .get(i)
                    .and_then(|v| v.parse().ok())
                    .ok_or("--limit requires a number")?;
            }
            "--wing" => {
                i += 1;
                wing = Some(args.get(i).ok_or("--wing requires a value")?.clone());
            }
            "--room" => {
                i += 1;
                room = Some(args.get(i).ok_or("--room requires a value")?.clone());
            }
            "--source" => {
                i += 1;
                source_file = Some(args.get(i).ok_or("--source requires a value")?.clone());
            }
            other => {
                if other.starts_with('-') && other != "-" {
                    return Err(format!("Unknown flag: {other}"));
                }
                if query.is_some() {
                    return Err("Only one query argument allowed".to_string());
                }
                query = Some(other.to_string());
            }
        }
        i += 1;
    }

    let query = query.ok_or(
        "Usage: mempalace search <query> [--limit N] [--wing W] [--room R] [--source FILE]",
    )?;
    Ok(SearchOpts {
        query,
        limit: limit.clamp(1, 100),
        wing,
        room,
        source_file,
    })
}

/// Run a search and print human-readable results. Uses the same hybrid
/// path as the MCP server; falls back to FTS-only when no embedder loads.
fn run_search(
    db: &db::Database,
    opts: &SearchOpts,
    embedder: Option<&embed::Embedder>,
) -> anyhow::Result<()> {
    let result = db.search_typed(
        &db::SearchQuery {
            query: &opts.query,
            limit: opts.limit,
            wing: opts.wing.as_deref(),
            room: opts.room.as_deref(),
            source_file: opts.source_file.as_deref(),
            ..Default::default()
        },
        embedder,
    )?;
    print!("{}", format_search_results(&result));
    Ok(())
}

/// Format a `db.search_typed` response as plain text, one block per hit.
fn format_search_results(result: &db::SearchResponse) -> String {
    use std::fmt::Write as _;
    if result.results.is_empty() {
        return format!(
            "No results ({} total drawers matched nothing).\n",
            result.total
        );
    }

    let mut out = String::new();
    for (i, hit) in result.results.iter().enumerate() {
        let snippet: String = hit.content.chars().take(160).collect();
        let _ = writeln!(
            out,
            "#{} [{}] {}/{} ({})",
            i + 1,
            hit.id,
            hit.wing,
            hit.room,
            hit.filed_at
        );
        let _ = writeln!(out, "  {snippet}");
        if let Some(sim) = hit.similarity {
            let _ = writeln!(out, "  similarity: {sim:.3}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> String {
        v.to_string()
    }

    /// Full argv, including argv[0], with `args[1..]` supplied by the test.
    fn argv(args: &[&str]) -> Vec<String> {
        std::iter::once(s("mempalace-mcp"))
            .chain(args.iter().map(|a| s(a)))
            .collect()
    }

    #[test]
    fn test_parse_command_help_aliases() {
        for flag in ["-h", "--help", "-help", "help"] {
            assert_eq!(
                parse_command(&argv(&[flag])),
                Ok(Cli::Help),
                "{flag} must print help"
            );
        }
    }

    #[test]
    fn test_parse_command_version_aliases() {
        for flag in ["-V", "--version"] {
            assert_eq!(parse_command(&argv(&[flag])), Ok(Cli::Version));
        }
    }

    #[test]
    fn test_parse_command_serves_only_with_no_subcommand() {
        assert_eq!(parse_command(&argv(&[])), Ok(Cli::Serve { light: false }));
    }

    #[test]
    fn parse_command_serve_light_flag() {
        assert_eq!(parse_command(&argv(&[])), Ok(Cli::Serve { light: false }));
        assert_eq!(
            parse_command(&argv(&["--light"])),
            Ok(Cli::Serve { light: true })
        );
        assert!(parse_command(&argv(&["--light", "--bogus"])).is_err());
    }

    #[test]
    fn test_parse_command_known_subcommands() {
        let cases = [
            ("info", Cli::Info),
            ("--info", Cli::Info),
            ("index", Cli::Index),
            ("index-sessions", Cli::IndexSessions),
            ("search", Cli::Search),
            ("import-palace", Cli::ImportPalace),
            ("reindex", Cli::Reindex),
        ];
        for (flag, expected) in cases {
            assert_eq!(parse_command(&argv(&[flag])), Ok(expected), "{flag}");
        }
    }

    #[test]
    fn parse_command_audit_and_export() {
        assert_eq!(
            parse_command(&argv(&["audit"])),
            Ok(Cli::Audit { json: false })
        );
        assert_eq!(
            parse_command(&argv(&["audit", "--json"])),
            Ok(Cli::Audit { json: true })
        );
        assert!(parse_command(&argv(&["audit", "--bogus"])).is_err());
        assert!(parse_command(&argv(&["audit", "--json", "--extra"])).is_err());

        assert_eq!(
            parse_command(&argv(&["export", "/tmp/out"])),
            Ok(Cli::Export { dir: s("/tmp/out") })
        );
        assert!(parse_command(&argv(&["export"])).is_err());
        assert!(parse_command(&argv(&["export", "--bogus"])).is_err());
        assert!(parse_command(&argv(&["export", "/tmp/out", "extra"])).is_err());
    }

    #[test]
    fn test_parse_command_rejects_typos_instead_of_serving() {
        // A mistyped flag or subcommand must error, never fall through to the
        // stdio server (that is what made `mempalace-mcp -help` look hung).
        for bad in ["--helo", "-help-me", "serch", "Reindex"] {
            let err = parse_command(&argv(&[bad])).expect_err("typo must not start the server");
            assert!(err.contains(bad), "error should name the bad token: {err}");
        }
    }

    #[test]
    fn test_usage_lists_every_subcommand_and_default_mode() {
        let usage = usage();
        for word in [
            "Usage:",
            "info",
            "search",
            "index",
            "index-sessions",
            "import-palace",
            "reindex",
            "audit",
            "export",
            "help",
            "--version",
            "--light",
            "MEMPALACE_PALACE_PATH",
        ] {
            assert!(usage.contains(word), "usage is missing {word:?}:\n{usage}");
        }
        assert!(
            usage.contains("MCP stdio server"),
            "usage must explain the no-argument default"
        );
    }

    #[test]
    fn test_cli_search_flag_parsing() {
        let args = vec![
            s("rust importer"),
            s("--limit"),
            s("10"),
            s("--wing"),
            s("codex"),
            s("--room"),
            s("backend"),
            s("--source"),
            s("/tmp/x.md"),
        ];
        let opts = parse_search_args(&args).unwrap();
        assert_eq!(opts.query, "rust importer");
        assert_eq!(opts.limit, 10);
        assert_eq!(opts.wing.as_deref(), Some("codex"));
        assert_eq!(opts.room.as_deref(), Some("backend"));
        assert_eq!(opts.source_file.as_deref(), Some("/tmp/x.md"));

        // Defaults and clamping.
        let opts = parse_search_args(&[s("q")]).unwrap();
        assert_eq!(opts.limit, 5);
        let opts = parse_search_args(&[s("q"), s("--limit"), s("500")]).unwrap();
        assert_eq!(opts.limit, 100);

        // Missing query → usage error.
        assert!(parse_search_args(&[]).is_err());
        // Unknown flag → error.
        assert!(parse_search_args(&[s("q"), s("--bogus")]).is_err());
    }

    #[test]
    fn test_format_search_results_prints_ranked_hits() {
        let result = db::SearchResponse {
            total: 2,
            limit: 10,
            offset: 0,
            results: vec![
                db::SearchHit {
                    id: s("a1"),
                    wing: s("codex"),
                    room: s("login-fix"),
                    filed_at: s("2026-08-01 10:00:00"),
                    similarity: Some(0.91),
                    content: s("Fixed the token refresh path in the login flow."),
                    source_file: None,
                    rank: 1.0,
                    distance: None,
                    expired: None,
                    possibly_superseded_by: None,
                },
                db::SearchHit {
                    id: s("b2"),
                    wing: s("opencode"),
                    room: s("misc"),
                    filed_at: s("2026-08-02 09:00:00"),
                    similarity: None,
                    content: s("Unrelated note about something else entirely."),
                    source_file: None,
                    rank: 0.5,
                    distance: None,
                    expired: None,
                    possibly_superseded_by: None,
                },
            ],
        };
        let out = format_search_results(&result);
        let a1_pos = out
            .find("#1 [a1] codex/login-fix (2026-08-01 10:00:00)")
            .unwrap();
        let b2_pos = out
            .find("#2 [b2] opencode/misc (2026-08-02 09:00:00)")
            .unwrap();
        assert!(a1_pos < b2_pos, "hits must appear in rank order");
        assert!(out.contains("token refresh path"));
        assert!(out.contains("similarity: 0.910"));
    }

    #[test]
    fn test_format_search_results_empty_shows_no_hits() {
        let result = db::SearchResponse {
            total: 42,
            limit: 10,
            offset: 0,
            results: vec![],
        };
        let out = format_search_results(&result);
        assert!(out.contains("No results"));
    }

    #[test]
    fn test_cli_search_wraps_db_search() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = db::Database::open(dir.path().to_str().unwrap()).unwrap();
        db.add_drawer_ex(
            "w",
            "target",
            "The zcode adapter opens foreign databases read-only.",
            None,
            "test",
            None,
            None,
        )
        .unwrap();
        db.add_drawer_ex(
            "w",
            "other",
            "Completely unrelated content about gardening tools and soil.",
            None,
            "test",
            None,
            None,
        )
        .unwrap();

        let opts = SearchOpts {
            query: s("zcode adapter read-only databases"),
            limit: 5,
            wing: None,
            room: None,
            source_file: None,
        };
        // Capture output by formatting what run_search would print.
        let result = db
            .search_typed(
                &db::SearchQuery {
                    query: &opts.query,
                    limit: opts.limit,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let out = format_search_results(&result);
        let target_pos = out
            .find("zcode adapter")
            .unwrap_or_else(|| panic!("no target hit; raw result: {result:?}"));
        let other_pos = out.find("gardening").unwrap_or(usize::MAX);
        assert!(target_pos < other_pos || other_pos == usize::MAX);
        assert!(out.contains("w/target"));
    }
}
