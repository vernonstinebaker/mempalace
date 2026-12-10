use anyhow::Result;
use std::path::Path;
use walkdir::WalkDir;

use crate::db::Database;
use crate::embed::Embedder;
use crate::log::log;

/// Directory names that are always skipped during indexing.
const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target", // Rust build output
    "__pycache__",
    ".venv",
    "venv",
    ".env", // Python virtualenv named .env
    "vendor",
    "dist",
    "build",
    ".build",
    "out",
    ".next",
    ".nuxt",
    ".svelte-kit",
    "coverage",
    ".nyc_output",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "buck-out",
    "bazel-out",
    ".gradle",
    ".idea",
    ".vscode",
    ".worktrees",
    "pods",        // iOS CocoaPods
    "deriveddata", // Xcode
];

/// Exact file names (case-insensitive) that are always skipped.
const SKIP_FILES: &[&str] = &[
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "cargo.lock",
    "go.sum",
    "gemfile.lock",
    "poetry.lock",
    "composer.lock",
    "pipfile.lock",
    "packages.lock.json",  // NuGet
    "project.assets.json", // .NET
    "npm-shrinkwrap.json",
];

/// File extensions treated as text (indexable).
/// Override at runtime with the `MEMPALACE_EXTENSIONS` env var:
///   `MEMPALACE_EXTENSIONS="rs,go,py,md"` (comma-separated, replaces the default list)
const DEFAULT_TEXT_EXTENSIONS: &[&str] = &[
    "rs",
    "c",
    "cpp",
    "cc",
    "cxx",
    "c++",
    "h",
    "hpp",
    "hh",
    "go",
    "py",
    "js",
    "mjs",
    "cjs",
    "ts",
    "tsx",
    "jsx",
    "html",
    "htm",
    "css",
    "scss",
    "sass",
    "less",
    "json",
    "toml",
    "yaml",
    "yml",
    "md",
    "mdx",
    "markdown",
    "txt",
    "sh",
    "bash",
    "zsh",
    "fish",
    "rb",
    "java",
    "kt",
    "kts",
    "swift",
    "lua",
    "sql",
    "env",
    "gitignore",
    "dockerfile",
    "makefile",
    "cmake",
    "nix",
    "vim",
    "el",
    "ex",
    "exs", // Elixir
    "erl",
    "hrl", // Erlang
    "hs",
    "lhs", // Haskell
    "ml",
    "mli", // OCaml
    "clj",
    "cljs", // Clojure
    "scala",
    "cs", // C#
    "fs",
    "fsi", // F#
    "php",
    "r",
    "jl", // Julia
    "tf",
    "tfvars", // Terraform
    "proto",  // Protobuf
    "graphql",
    "gql",
    "svelte",
    "vue",
];

/// Max file size to index (500 KB)
const MAX_FILE_BYTES: u64 = 500 * 1024;

/// Max content length stored per drawer (4000 chars)
const MAX_CONTENT_CHARS: usize = 4000;

/// Resolve the active extension list: `MEMPALACE_EXTENSIONS` env var overrides the default.
fn active_extensions() -> Vec<String> {
    if let Ok(val) = std::env::var("MEMPALACE_EXTENSIONS") {
        let exts: Vec<String> = val
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !exts.is_empty() {
            return exts;
        }
    }
    DEFAULT_TEXT_EXTENSIONS
        .iter()
        .map(ToString::to_string)
        .collect()
}

pub fn index_directory(db: &Database, root: &str, embedder: Option<&Embedder>) -> Result<usize> {
    index_directory_with(
        db,
        root,
        embedder,
        IndexOptions {
            wing: None,
            limit: 0,
            dry_run: false,
        },
    )
}

#[derive(Clone, Copy)]
pub struct IndexOptions<'a> {
    pub wing: Option<&'a str>,
    pub limit: usize,
    pub dry_run: bool,
}

struct IgnoreRule {
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

impl IgnoreRule {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return None;
        }
        let (negated, rest) = trimmed
            .strip_prefix('!')
            .map_or((false, trimmed), |r| (true, r));
        let (dir_only, rest) = rest.strip_suffix('/').map_or((false, rest), |r| (true, r));
        let (leading_slash, rest) = rest.strip_prefix('/').map_or((false, rest), |r| (true, r));
        if rest.is_empty() {
            return None;
        }
        let anchored = leading_slash || rest.contains('/');
        Some(Self {
            pattern: rest.to_string(),
            negated,
            dir_only,
            anchored,
        })
    }

    fn matches(&self, rel_slash: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        if self.anchored {
            glob_match(&self.pattern, rel_slash)
        } else {
            let basename = rel_slash.rsplit('/').next().unwrap_or(rel_slash);
            segment_glob_match(&self.pattern, basename)
        }
    }
}

struct IgnoreRules {
    rules: Vec<IgnoreRule>,
}

impl IgnoreRules {
    fn load(root: &Path) -> Self {
        let mut rules = Vec::new();
        let sources = [
            root.join(".git").join("info").join("exclude"),
            root.join(".gitignore"),
        ];
        for src in sources {
            if let Ok(text) = std::fs::read_to_string(src) {
                rules.extend(text.lines().filter_map(IgnoreRule::parse));
            }
        }
        Self { rules }
    }

    fn is_ignored(&self, rel: &Path, is_dir: bool) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let rel_slash = rel.to_string_lossy().replace('\\', "/");
        let mut ignored = false;
        for rule in &self.rules {
            if rule.matches(&rel_slash, is_dir) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

fn advance_wildcard_row(dp: &[bool]) -> Vec<bool> {
    let mut next = vec![false; dp.len()];
    let mut seen = false;
    for (idx, &prev) in dp.iter().enumerate() {
        seen = seen || prev;
        next[idx] = seen;
    }
    next
}

fn advance_exact_row<T>(dp: &[bool], items: &[T], matches: impl Fn(&T) -> bool) -> Vec<bool> {
    let mut next = vec![false; dp.len()];
    for (idx, item) in items.iter().enumerate() {
        if dp[idx] && matches(item) {
            next[idx + 1] = true;
        }
    }
    next
}

/// Match a slash-separated path pattern (supporting `**`, `*`, `?`) against a path.
fn glob_match(pattern: &str, text: &str) -> bool {
    let txt_segs: Vec<&str> = text.split('/').collect();
    let mut dp = vec![false; txt_segs.len() + 1];
    dp[0] = true;
    for pat in pattern.split('/') {
        dp = if pat == "**" {
            advance_wildcard_row(&dp)
        } else {
            advance_exact_row(&dp, &txt_segs, |txt| segment_glob_match(pat, txt))
        };
    }
    dp[txt_segs.len()]
}

/// Match a single path segment pattern (supporting `*` and `?`) against a segment.
fn segment_glob_match(pattern: &str, text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut dp = vec![false; chars.len() + 1];
    dp[0] = true;
    for p_ch in pattern.chars() {
        dp = if p_ch == '*' {
            advance_wildcard_row(&dp)
        } else {
            advance_exact_row(&dp, &chars, |&t_ch| p_ch == '?' || p_ch == t_ch)
        };
    }
    dp[chars.len()]
}

fn is_worktree_dir(root: &Path, entry_path: &Path) -> bool {
    let rel = entry_path.strip_prefix(root).unwrap_or(entry_path);
    let mut prev_claude = root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(".claude"));
    for comp in rel.components() {
        let name = comp.as_os_str().to_str().unwrap_or("");
        if name.eq_ignore_ascii_case(".worktrees")
            || (prev_claude && name.eq_ignore_ascii_case("worktrees"))
        {
            return true;
        }
        prev_claude = name.eq_ignore_ascii_case(".claude");
    }
    false
}

fn should_visit_entry(entry: &walkdir::DirEntry, root: &Path, ignore: &IgnoreRules) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
    let is_dir = entry.file_type().is_dir();
    if is_dir {
        let name = entry.file_name().to_str().unwrap_or("");
        if name.starts_with('.')
            || SKIP_DIRS.contains(&name.to_lowercase().as_str())
            || is_worktree_dir(root, entry.path())
        {
            return false;
        }
    }
    !ignore.is_ignored(rel, is_dir)
}

fn is_indexable_file(path: &Path, extensions: &[String]) -> bool {
    if path.is_dir() {
        return false;
    }
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if file_name.starts_with('.') {
        return false;
    }
    let name_lower = file_name.to_lowercase();
    if SKIP_FILES.contains(&name_lower.as_str()) {
        return false;
    }
    let Ok(meta) = path.metadata() else {
        return false;
    };
    if meta.len() == 0 || meta.len() > MAX_FILE_BYTES {
        return false;
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => extensions.contains(&ext.to_lowercase()),
        None => matches!(
            name_lower.as_str(),
            "makefile" | "dockerfile" | "readme" | "license" | "gitignore" | "gitattributes"
        ),
    }
}

fn resolve_wing_name(root_path: &Path, wing: Option<&str>) -> String {
    wing.map_or_else(
        || {
            root_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("files")
                .to_lowercase()
                .replace(' ', "_")
        },
        ToString::to_string,
    )
}

struct IndexContext<'a> {
    db: &'a Database,
    embedder: Option<&'a Embedder>,
    root_path: &'a Path,
    wing_name: &'a str,
    dry_run: bool,
}

fn apply_mtime(db: &Database, id: &str, path: &Path) {
    if let Ok(meta) = path.metadata() {
        if let Ok(mtime) = meta.modified() {
            if let Ok(ts) = systemtime_to_sql(mtime) {
                let _ = db.set_authored_at(id, &ts);
            }
        }
    }
}

fn index_single_file(ctx: &IndexContext<'_>, path: &Path) -> bool {
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    if content.trim().is_empty() {
        return false;
    }
    if ctx.dry_run {
        return true;
    }
    let rel = path.strip_prefix(ctx.root_path).unwrap_or(path);
    let room_name = slugify_path(rel);
    let content_truncated: String = content.chars().take(MAX_CONTENT_CHARS).collect();
    let stored = format!("FILE: {}\n\n{content_truncated}", path.display());
    let source_file = path.to_str().unwrap_or("");
    match ctx.db.add_drawer(
        ctx.wing_name,
        &room_name,
        &stored,
        Some(source_file),
        "indexer",
        ctx.embedder,
    ) {
        Ok(id) => {
            apply_mtime(ctx.db, &id, path);
            true
        }
        Err(err) => {
            log!("warn", "skipping {}: {err}", path.display());
            false
        }
    }
}

pub fn index_directory_with(
    db: &Database,
    root: &str,
    embedder: Option<&Embedder>,
    opts: IndexOptions<'_>,
) -> Result<usize> {
    let root_path = Path::new(root).canonicalize()?;
    let wing_name = resolve_wing_name(&root_path, opts.wing);
    let extensions = active_extensions();
    let ignore = IgnoreRules::load(&root_path);
    let ctx = IndexContext {
        db,
        embedder,
        root_path: &root_path,
        wing_name: &wing_name,
        dry_run: opts.dry_run,
    };

    let mut count = 0usize;
    for entry in WalkDir::new(&root_path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| should_visit_entry(e, &root_path, &ignore))
        .filter_map(Result::ok)
    {
        if !is_indexable_file(entry.path(), &extensions) {
            continue;
        }
        if opts.limit > 0 && count >= opts.limit {
            break;
        }
        if index_single_file(&ctx, entry.path()) {
            count += 1;
        }
    }

    Ok(count)
}

fn systemtime_to_sql(time: std::time::SystemTime) -> Result<String> {
    let secs = time
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|err| anyhow::anyhow!("{err}"))?
        .as_secs();
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    // Civil date from days since epoch (Howard Hinnant algorithm)
    let shifted = days.cast_signed() + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = (shifted - era * 146_097).cast_unsigned();
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let base_year = year_of_era.cast_signed() + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_idx = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_idx + 2) / 5 + 1;
    let month = if month_idx < 10 {
        month_idx + 3
    } else {
        month_idx - 9
    };
    let year = if month <= 2 { base_year + 1 } else { base_year };
    Ok(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}"
    ))
}

/// Turn a relative path into a slug suitable for a room name.
/// e.g. "src/db.rs" → "src-db-rs"
fn slugify_path(path: &Path) -> String {
    let s = path.to_str().unwrap_or("unknown");
    s.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' => c.to_ascii_lowercase(),
            _ => '-',
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slugify_path_simple() {
        let p = std::path::Path::new("src/db.rs");
        assert_eq!(slugify_path(p), "src-db-rs");
    }

    #[test]
    fn test_slugify_path_complex() {
        let p = std::path::Path::new("projects/nested/deep/file.go");
        assert_eq!(slugify_path(p), "projects-nested-deep-file-go");
    }

    #[test]
    fn test_slugify_path_extensionless() {
        let p = std::path::Path::new("Makefile");
        assert_eq!(slugify_path(p), "makefile");
    }

    #[test]
    fn test_slugify_path_hidden_file() {
        let p = std::path::Path::new(".gitignore");
        // "." → "-", then "gitignore" → "gitignore"
        // Combined: "-gitignore" → trim_matches('-') → "gitignore"
        assert_eq!(slugify_path(p), "gitignore");
    }

    #[test]
    fn test_active_extensions_default() {
        let exts = active_extensions();
        // Core extensions should always be present
        assert!(exts.contains(&"rs".to_string()));
        assert!(exts.contains(&"py".to_string()));
        assert!(exts.contains(&"go".to_string()));
        assert!(exts.contains(&"md".to_string()));
        assert!(exts.contains(&"js".to_string()));
        assert!(exts.contains(&"txt".to_string()));
    }

    #[test]
    fn test_active_extensions_env_override() {
        std::env::set_var("MEMPALACE_EXTENSIONS", "go,py");
        let exts = active_extensions();
        std::env::remove_var("MEMPALACE_EXTENSIONS");
        assert_eq!(exts, vec!["go".to_string(), "py".to_string()]);
    }

    #[test]
    fn test_active_extensions_empty_env_uses_default() {
        std::env::set_var("MEMPALACE_EXTENSIONS", "");
        let exts = active_extensions();
        std::env::remove_var("MEMPALACE_EXTENSIONS");
        // Should fall back to default (which is long)
        assert!(exts.len() > 5);
    }

    #[test]
    fn test_skip_dirs_are_lowercase() {
        for d in SKIP_DIRS {
            assert_eq!(
                *d,
                d.to_lowercase(),
                "SKIP_DIRS entry '{d}' must be lowercase"
            );
        }
    }

    #[test]
    fn test_skip_files_are_lowercase() {
        for f in SKIP_FILES {
            assert_eq!(f, &f.to_lowercase(), "SKIP_FILES must be lowercase");
        }
    }

    #[test]
    fn test_mine_indexes_text_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.rs"), "fn a() {}").unwrap();
        std::fs::write(src.join("b.log"), "not indexed typically").unwrap();
        let palace = tmp.path().join("palace");
        let db = Database::open(palace.to_str().unwrap()).unwrap();
        let n = index_directory(&db, src.to_str().unwrap(), None).unwrap();
        assert!(n >= 1);
        assert!(db.get_drawer_count() >= 1);
    }

    #[test]
    fn test_mine_dry_run_writes_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.rs"), "fn a() {}").unwrap();
        let palace = tmp.path().join("palace");
        let db = Database::open(palace.to_str().unwrap()).unwrap();
        let n = index_directory_with(
            &db,
            src.to_str().unwrap(),
            None,
            IndexOptions {
                wing: None,
                limit: 0,
                dry_run: true,
            },
        )
        .unwrap();
        assert!(n >= 1);
        assert_eq!(db.get_drawer_count(), 0);
    }

    #[test]
    fn test_mine_limit_caps_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.rs"), "fn a() {}").unwrap();
        std::fs::write(src.join("b.rs"), "fn b() {}").unwrap();
        std::fs::write(src.join("c.rs"), "fn c() {}").unwrap();
        let palace = tmp.path().join("palace");
        let db = Database::open(palace.to_str().unwrap()).unwrap();
        let n = index_directory_with(
            &db,
            src.to_str().unwrap(),
            None,
            IndexOptions {
                wing: None,
                limit: 1,
                dry_run: false,
            },
        )
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(db.get_drawer_count(), 1);
    }

    #[test]
    fn test_index_file_sets_authored_at_from_mtime() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.rs"), "fn a() {}").unwrap();
        let palace = tmp.path().join("palace");
        let db = Database::open(palace.to_str().unwrap()).unwrap();
        index_directory(&db, src.to_str().unwrap(), None).unwrap();
        let n: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM drawers WHERE authored_at IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(n >= 1);
    }

    #[test]
    fn test_mine_missing_dir_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let palace = tmp.path().join("palace");
        let db = Database::open(palace.to_str().unwrap()).unwrap();
        let err = index_directory(&db, "/no/such/mempalace/src", None).unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn indexer_honors_git_info_exclude() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let git_info = repo.join(".git").join("info");
        let ignored_dir = repo.join("ignored_dir");
        std::fs::create_dir_all(&git_info).unwrap();
        std::fs::create_dir_all(&ignored_dir).unwrap();

        std::fs::write(
            git_info.join("exclude"),
            "# local exclude\nsecret.rs\nignored_dir/\n*.tmp.md\n",
        )
        .unwrap();
        std::fs::write(repo.join(".gitignore"), "gitignored.rs\n").unwrap();

        std::fs::write(repo.join("keep.rs"), "fn keep() {}").unwrap();
        std::fs::write(repo.join("secret.rs"), "fn secret() {}").unwrap();
        std::fs::write(ignored_dir.join("nested.rs"), "fn nested() {}").unwrap();
        std::fs::write(repo.join("notes.tmp.md"), "# temp notes").unwrap();
        std::fs::write(repo.join("gitignored.rs"), "fn ignored() {}").unwrap();

        let palace = tmp.path().join("palace");
        let db = Database::open(palace.to_str().unwrap()).unwrap();
        let n = index_directory(&db, repo.to_str().unwrap(), None).unwrap();
        assert_eq!(n, 1, "only keep.rs should be indexed");
        assert_eq!(db.get_drawer_count(), 1);
    }

    #[test]
    fn indexer_skips_dot_worktrees_and_claude_worktrees() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let dot_wt = repo.join(".worktrees").join("feat-branch");
        let claude_wt = repo.join(".claude").join("worktrees").join("agent-1");
        std::fs::create_dir_all(&dot_wt).unwrap();
        std::fs::create_dir_all(&claude_wt).unwrap();

        std::fs::write(repo.join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(dot_wt.join("dup.rs"), "fn dup() {}").unwrap();
        std::fs::write(claude_wt.join("dup2.rs"), "fn dup2() {}").unwrap();
        std::fs::write(repo.join(".claude").join("notes.md"), "# claude notes").unwrap();

        let palace = tmp.path().join("palace");
        let db = Database::open(palace.to_str().unwrap()).unwrap();
        let n = index_directory(&db, repo.to_str().unwrap(), None).unwrap();
        assert_eq!(n, 1, "only main.rs should be indexed from repo root");

        // Also verify indexing .claude directly skips .claude/worktrees
        let palace2 = tmp.path().join("palace2");
        let db2 = Database::open(palace2.to_str().unwrap()).unwrap();
        let n2 = index_directory(&db2, repo.join(".claude").to_str().unwrap(), None).unwrap();
        assert_eq!(
            n2, 1,
            "notes.md should be indexed while .claude/worktrees is skipped"
        );
    }
}
