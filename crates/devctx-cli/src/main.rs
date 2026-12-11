//! `devctx` — command-line entry point for the DevCtxEngine Rust rewrite.
//!
//! F5 wires the real pipeline: `init`, `status`, `index`, `search`. Building the
//! embedder pulls in fastembed/ort (the `local` provider) and downloads the
//! model on first use.

mod compact_cli;
mod help_map;
mod hooks;
mod init_wizard;
mod mcp_configure;
mod models;
mod prompt_ui;
mod remote;
mod transfer;
mod transfer_apply;
mod update_check;
mod watch;
mod wizard_text;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use devctx_central::{project_json, Central, CentralPaths, RegisterRequest};
use devctx_core::config::{find_config_file, Project, ProjectConfig};
use devctx_core::{SearchFilter, SearchResult};
use devctx_embed::{create_provider, EmbedSettings, EmbeddingProvider};
use devctx_index::{run as index_run, IndexRequest, ProgressSink};
use devctx_memory::{memory_stats, recall, remember, RecallQuery, RememberRequest};
use devctx_rerank::{create_reranker, RerankSettings};
use devctx_search::SearchMode;
use devctx_store::Store;
use devctx_summarize::{create_summarizer, SummarizeSettings};
use mcp_configure::{McpClient, Options, Scope};
use serde::Serialize;

/// Default bind address for the project server (and the `--addr` default that
/// `serve --central` overrides with a per-home port).
const DEFAULT_ADDR: &str = "127.0.0.1:8080";

/// Git-aware AI code intelligence tool.
#[derive(Debug, Parser)]
#[command(name = "devctx", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Initialize DevCtxEngine tracking for a repository.
    Init {
        /// Repository path (defaults to the current directory).
        path: Option<PathBuf>,
        /// Project name (defaults to the directory name).
        #[arg(long)]
        name: Option<String>,
        /// Group this repository belongs to: a product spanning several repos,
        /// which then share a memory tier between them.
        #[arg(long)]
        group: Option<String>,
        /// Embedding model (see `devctx models`). On the first project it also
        /// becomes the machine's default and the vector space of shared
        /// memories; afterwards it applies to this project only.
        #[arg(long)]
        model: Option<String>,
        /// Directory for this project's index. Default: inside the repository.
        #[arg(long)]
        state_dir: Option<String>,
        /// Take the defaults without asking, and without confirming. Never
        /// downloads model files by itself: add `--download` for that.
        #[arg(long)]
        yes: bool,
        /// Download the chosen model's files if they are missing (hundreds of
        /// MB), without asking. Ignored when the machine is set to offline.
        #[arg(long)]
        download: bool,
    },
    /// List the embedding models available, or download one that needs files.
    Models {
        /// Download a user-defined ONNX model (e.g. `ml-granite`) into the
        /// shared model cache. Without it, the models are listed.
        #[arg(long)]
        download: Option<String>,
    },
    /// Replace this binary with the latest published release.
    Update,
    /// Show repository and index status.
    Status,
    /// Index the current repository (git diff → parse → chunk → embed → store).
    Index {
        /// Force a full reindex instead of incremental.
        #[arg(long)]
        full: bool,
        /// The branch to index, which need not be the one checked out — a
        /// repository with worktrees has several live at once and only one on
        /// disk. Defaults to the first entry of `indexing.branches`, then to
        /// whatever is checked out. The branch must exist in git.
        #[arg(long)]
        branch: Option<String>,
    },
    /// Repair an index left inconsistent by an unclean shutdown.
    Repair,
    /// Rewrite the index into a new file to give back the space full runs
    /// leave behind (stops this project's server while it runs). The original
    /// stays in place on any failure; the memories are saved next to it first.
    Compact {
        /// Show what it would do (blocks, free space, the checks), and do
        /// nothing.
        #[arg(long)]
        dry_run: bool,
        /// Rewrite it even with no free space to give back.
        #[arg(long)]
        force: bool,
        /// Keep the original as `<index>.pre-compact` (a hard link: needs as
        /// much disk again).
        #[arg(long)]
        keep_original: bool,
    },
    /// Semantic search across the indexed code.
    Search {
        /// The search query.
        query: String,
        /// Maximum results.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Restrict to a language (store `language` value).
        #[arg(long)]
        language: Option<String>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
        format: OutputFormat,
        /// Disable cross-encoder reranking (return raw vector-search order).
        #[arg(long)]
        no_rerank: bool,
        /// Keyword (BM25) search instead of semantic vector search.
        #[arg(long)]
        keyword: bool,
        /// Hybrid search: fuse vector + keyword (BM25) via reciprocal rank fusion.
        #[arg(long)]
        hybrid: bool,
        /// Keep only one kind of file: code, test, doc or config. Without it,
        /// tests/docs/config are demoted in the ranking, not excluded.
        #[arg(long)]
        kind: Option<String>,
        /// Drop test files from the results (they are only demoted by default).
        #[arg(long)]
        no_tests: bool,
    },
    /// Run the MCP server over stdio, or `mcp configure` a client.
    Mcp {
        /// Project root for the server (defaults to discovery from the cwd).
        #[arg(long)]
        project: Option<PathBuf>,
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    /// Save a memory (deduplicated by topic key or content).
    Remember {
        /// The memory content.
        content: String,
        /// Short title.
        #[arg(long)]
        title: Option<String>,
        /// Memory type (decision/note/bug/insight/architecture/…).
        #[arg(long = "type", default_value = "note")]
        memory_type: String,
        /// Topic key (upsert-by-topic).
        #[arg(long)]
        topic: Option<String>,
        /// Comma-separated tags.
        #[arg(long)]
        tags: Option<String>,
        /// Where the memory belongs: this project, or every project.
        #[arg(long, value_enum, default_value_t = MemoryScope::Local)]
        scope: MemoryScope,
        /// Comma-separated files this memory is about. Fill it in and the
        /// memory becomes findable from the symbols in those files, via
        /// `memories_by_symbol`; leave it out and it is findable only by text.
        #[arg(long)]
        files: Option<String>,
    },
    /// Recall memories relevant to a query.
    Recall {
        /// The query.
        query: String,
        /// Maximum results.
        #[arg(long, default_value_t = 5)]
        limit: usize,
        /// Which memories to search.
        #[arg(long, value_enum, default_value_t = MemoryScope::All)]
        scope: MemoryScope,
        /// Only global memories contributed by this repository.
        #[arg(long)]
        repo: Option<String>,
        /// Output format. `json` prints `{"memories": [...]}`, which is what
        /// the group fan-out parses when it asks each member for its own.
        #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
        format: OutputFormat,
    },
    /// Show memory counts for the project.
    MemoryStats,
    /// Permanently delete one memory by id, wherever it lives.
    MemoryForget {
        /// The memory id, as reported by `recall` or `remember`.
        id: String,
    },
    /// Export or import memories as JSONL.
    Memories {
        #[command(subcommand)]
        action: MemoriesAction,
    },
    /// Permanently delete every memory stored under one `project` key, and the
    /// vectors that belong to them.
    MemoryPurge {
        /// The key to purge, e.g. `@global` for rows an import left in the
        /// wrong store. Not a project *name* — the reserved key as stored.
        #[arg(long)]
        project: String,
        /// Report what would go without deleting anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Import memories from an old DevAI SQLite DB into DuckDB (re-embedded).
    Migrate {
        /// Old SQLite DB path (default: this project's `.devai`, then the global one).
        #[arg(long)]
        from: Option<PathBuf>,
        /// List what would be imported without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Keep each memory's original project name instead of the current one.
        #[arg(long)]
        keep_project: bool,
    },
    /// Read a symbol's definition and code.
    Symbol {
        /// The symbol name. Bare (`charge`) or qualified (`Card.charge`).
        name: String,
        /// Maximum definitions to show.
        #[arg(long, default_value_t = 5)]
        limit: usize,
    },
    /// Assemble one budgeted brief for a question: what is already known, the
    /// code that ranks highest, and the memories recorded against those files.
    Context {
        /// What context is needed, in natural language.
        query: String,
        /// Token budget for the whole brief.
        #[arg(long, default_value_t = 4096)]
        max_tokens: usize,
        /// Leave memories out and return code only.
        #[arg(long)]
        no_memories: bool,
        /// Add the related section: callers, callees and supertypes of the
        /// best code hits, as signatures (off by default in this version).
        #[arg(long, conflicts_with = "no_related")]
        related: bool,
        /// Leave the related section out.
        #[arg(long)]
        no_related: bool,
        /// Hops of the related section: 1 (default) or 2.
        #[arg(long)]
        hops: Option<u8>,
    },
    /// Show the blast radius (transitive callers/callees) of a symbol.
    Impact {
        /// The symbol to analyze.
        symbol: String,
        /// Traversal depth.
        #[arg(long, default_value_t = 3)]
        depth: usize,
        /// Lowest confidence of the calls followed: high, medium (default) or low.
        /// What it leaves out is counted, not listed.
        #[arg(long)]
        min_confidence: Option<String>,
        /// List symbols of test files too (by default they are counted only).
        #[arg(long)]
        include_tests: bool,
        /// List external (library) callees too (by default they are counted only).
        #[arg(long)]
        include_external: bool,
        /// Symbols per direction (default 200; 0 = no cap).
        #[arg(long)]
        max_nodes: Option<usize>,
        /// Follow direct calls only: no dispatch through interfaces, abstract
        /// classes or traits (callers of the method an implementation
        /// overrides, implementations of an interface method).
        #[arg(long)]
        no_dispatch: bool,
    },
    /// Walk the symbol graph from a symbol, along the relations asked (calls,
    /// instantiates, imports, inherits, implements, contains, references).
    Traverse {
        /// Where to start: a bare, qualified or `file::name` symbol, or a file
        /// path. Omit it to start from `--sym`.
        symbol: Option<String>,
        /// Start from exactly this definition (the hex `sym` of a node).
        #[arg(long)]
        sym: Option<String>,
        /// Relations, comma-separated, or `all` (default calls).
        #[arg(long)]
        kinds: Option<String>,
        /// in, out (default) or both.
        #[arg(long = "dir", alias = "direction")]
        direction: Option<String>,
        /// Levels, 1 to 4.
        #[arg(long, default_value_t = 1)]
        depth: usize,
        /// Lowest confidence of the edges followed: high, medium (default) or low.
        #[arg(long)]
        min_confidence: Option<String>,
        /// List symbols of test files too (by default they are counted only).
        #[arg(long)]
        include_tests: bool,
        /// List external (library) destinations too (by default they are counted only).
        #[arg(long)]
        include_external: bool,
        /// With calls: no dispatch through interfaces, abstract classes or traits.
        #[arg(long)]
        no_dispatch: bool,
        /// Nodes per page (default 50).
        #[arg(long)]
        limit: Option<usize>,
        /// Skip this many nodes (the next_offset of the previous page).
        #[arg(long)]
        offset: Option<usize>,
        /// Print the tool's JSON answer instead of the listing.
        #[arg(long)]
        json: bool,
    },
    /// A map of the repository for orientation: the signatures of the symbols
    /// most relevant to a focus, grouped by file, within a token budget.
    Map {
        /// Tokens the map may take (default 1024; at least 256 is used).
        #[arg(long)]
        budget: Option<usize>,
        /// Files you have open or are editing (repeatable, or comma-separated):
        /// what they use ranks first; they are not listed themselves.
        #[arg(long, value_delimiter = ',')]
        focus: Vec<String>,
        /// Symbols the task is about (repeatable, or comma-separated).
        #[arg(long = "symbol", value_delimiter = ',')]
        symbols: Vec<String>,
        /// The task in words: its identifiers count as focus symbols.
        #[arg(long)]
        query: Option<String>,
    },
    /// The structure of one file, to locate where something is: its symbols
    /// with signatures and line ranges, nested, without bodies.
    Skeleton {
        /// The file: relative to the working directory (or absolute).
        file: String,
    },
    /// Progress on the plans under `plans/` (markdown, source of truth). No daemon, no store:
    /// reads markdown from disk. Fast enough for a shell-startup hook.
    PlanStatus {
        /// Plan id (PLAN-005, 005, 5, or the directory name). Omit to list every plan.
        plan: Option<String>,
        #[arg(long, value_enum, default_value = "table")]
        format: OutputFormat,
    },
    /// List framework-aware HTTP routes.
    Routes {
        /// Filter by HTTP method.
        #[arg(long)]
        method: Option<String>,
        /// Filter by path substring.
        #[arg(long)]
        path: Option<String>,
    },
    /// Summarize a file (extractive by default; query-focusable).
    Summarize {
        /// File to summarize.
        path: PathBuf,
        /// Focus the summary on a query.
        #[arg(long)]
        query: Option<String>,
        /// Target length in tokens (overrides config).
        #[arg(long)]
        tokens: Option<usize>,
    },
    /// Serve the HTTP REST API.
    Api {
        /// Address to bind (host:port).
        #[arg(long, default_value = DEFAULT_ADDR)]
        addr: String,
        /// Bearer token required on all routes except /health (or DEVCTX_API_TOKEN).
        #[arg(long)]
        token: Option<String>,
    },
    /// Open the interactive terminal UI (search, graph & memories).
    Tui {
        /// Project to open, by registered name or path. Without it: the project
        /// in the current directory, else the only registered one.
        #[arg(long)]
        project: Option<String>,
    },
    /// Serve the web dashboard (call-graph + memories) in a browser.
    Web {
        /// Address to bind (host:port).
        #[arg(long, default_value = DEFAULT_ADDR)]
        addr: String,
        /// Don't try to open the dashboard in a browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Run the long-lived server that owns the DB; other commands route to it.
    Serve {
        /// Address to bind (host:port).
        #[arg(long, default_value = DEFAULT_ADDR)]
        addr: String,
        /// Bearer token required on all routes except /health (or DEVCTX_API_TOKEN).
        #[arg(long)]
        token: Option<String>,
        /// Exit after this many seconds with no request (0 = never; used by auto-spawn).
        #[arg(long, default_value_t = 0)]
        idle: u64,
        /// Stop a running server for this project instead of starting one.
        #[arg(long)]
        stop: bool,
        /// Own the central store (registry + global memories) instead of a project.
        #[arg(long)]
        central: bool,
    },
    /// Watch the work tree and re-index files as they are saved.
    Watch {
        /// Seconds to wait after the last change before indexing.
        #[arg(long, default_value_t = 3)]
        debounce: u64,
    },
    /// Install or remove the git hook that re-indexes after each commit.
    Hooks {
        #[command(subcommand)]
        action: HooksAction,
    },
    /// Re-index registered projects (incremental by default).
    Reindex {
        /// Every active project in the registry.
        #[arg(long)]
        all: bool,
        /// Named project(s); repeatable. Defaults to the current project.
        #[arg(long = "project")]
        projects: Vec<String>,
        /// Force a full reindex instead of incremental.
        #[arg(long)]
        full: bool,
    },
    /// Manage the central registry of projects DevCtxEngine knows about.
    Projects {
        #[command(subcommand)]
        action: ProjectsAction,
    },
}

/// Actions under `devctx hooks`.
#[derive(Debug, Subcommand)]
enum HooksAction {
    /// Install the `post-commit` and `post-merge` hooks (safe to re-run).
    Install,
    /// Remove them, leaving any of your own hook code in place.
    Uninstall,
    /// Report which hooks are installed and what they do not cover.
    Status,
}

/// Actions under `devctx projects`.
#[derive(Debug, Subcommand)]
enum ProjectsAction {
    /// Register a repository (or update its entry).
    Add {
        /// Repository path (defaults to the current directory).
        path: Option<PathBuf>,
        /// Project name (defaults to the config's name, then the directory).
        #[arg(long)]
        name: Option<String>,
        /// Description, so an agent can pick a project without opening it.
        #[arg(long, default_value = "")]
        description: String,
        /// Comma-separated tags.
        #[arg(long, default_value = "")]
        tags: String,
        /// Create `.devctx/config.yaml` from the central defaults when missing.
        #[arg(long)]
        init: bool,
    },
    /// List registered projects.
    List {
        /// Include deactivated projects.
        #[arg(long)]
        all: bool,
        /// Print JSON instead of a table.
        #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
        format: OutputFormat,
    },
    /// Show one project in full.
    Show {
        /// Project name.
        name: String,
    },
    /// Re-read a project's `.devctx/config.yaml` into the registry.
    Refresh {
        /// Project name.
        name: String,
    },
    /// Remove a project from the registry (the repository is left untouched).
    Rm {
        /// Project name.
        name: String,
        /// Deactivate instead of deleting, keeping the row and its history.
        #[arg(long)]
        deactivate: bool,
    },
}

/// Which memories a command applies to.
/// What `devctx memories` can do.
#[derive(Debug, Subcommand)]
enum MemoriesAction {
    /// Write memories to stdout, one JSON object per line.
    Export {
        /// Which memories: `local`, `group`, or `global`.
        #[arg(long, default_value = "local")]
        scope: String,
        /// Within a shared scope, only what this repository contributed.
        #[arg(long)]
        repo: Option<String>,
    },
    /// Link memories to the code they name, for memories saved before the
    /// junction existed — migrated, imported, or written by an older build.
    ///
    /// Run it once per repository: it links only the files this one has
    /// indexed, so a shared memory's links land wherever its files actually
    /// live. Safe to repeat.
    BackfillLinks {
        /// Report what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Also recover file paths from a memory's own text, for memories that
        /// name no files at all — about half of a corpus written before the
        /// field existed. Every recovered path is checked against the index
        /// before it is linked, so a library name that looks like a file is
        /// dropped rather than linked to nothing. Off by default: the
        /// derivation is weaker than a stated `files` field.
        #[arg(long)]
        from_text: bool,
    },
    /// Read memories from a JSONL file. Only ever adds; never overwrites.
    Import {
        /// The file to read.
        file: PathBuf,
        /// Put every memory in this scope, whatever the file says.
        #[arg(long)]
        scope: Option<String>,
        /// Report what would happen without writing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum MemoryScope {
    /// This project only.
    Local,
    /// The repositories of this project's group (see `project.group`).
    Group,
    /// The shared central store, visible from every project.
    Global,
    /// Every tier that applies, fused by rank.
    All,
}

/// Search output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    /// Human-readable table.
    Table,
    /// JSON array.
    Json,
}

/// Actions under `devctx mcp`.
#[derive(Debug, Subcommand)]
enum McpAction {
    /// Register DevCtxEngine as an MCP server in an AI client.
    Configure {
        /// Target client.
        #[arg(long, value_enum, default_value_t = McpClient::ClaudeCode)]
        client: McpClient,
        /// Config scope.
        #[arg(long, value_enum, default_value_t = Scope::Project)]
        scope: Scope,
        /// Server name under `mcpServers`.
        #[arg(long, default_value = "devctx")]
        name: String,
        /// Remove the entry instead of adding it.
        #[arg(long)]
        remove: bool,
        /// Print the resulting config without writing it.
        #[arg(long)]
        show: bool,
        /// Extra env entries (`KEY=VALUE`), repeatable.
        #[arg(long = "env")]
        envs: Vec<String>,
    },
}

fn main() -> Result<()> {
    // Parsed through the builder rather than `Cli::parse()` so the command map
    // can be chosen at run time: it is the one part of the help that is
    // translated, and the language lives in the project's config.
    let cli = {
        use clap::{CommandFactory as _, FromArgMatches as _};
        let cmd = Cli::command().after_help(help_map::text(help_map::language()));
        Cli::from_arg_matches(&cmd.get_matches())?
    };
    match cli.command {
        Command::Init {
            path,
            name,
            group,
            model,
            state_dir,
            yes,
            download,
        } => cmd_init(path, name, group, model, state_dir, yes, download),
        Command::Models { download } => cmd_models(download),
        Command::Update => models::self_update("hector-manny/DevCtxEngine", env!("CARGO_PKG_VERSION")),
        Command::Status => cmd_status(),
        Command::Index { full, branch } => cmd_index(full, branch),
        Command::Repair => cmd_repair(),
        Command::Compact {
            dry_run,
            force,
            keep_original,
        } => cmd_compact(dry_run, force, keep_original),
        Command::Search {
            query,
            limit,
            language,
            format,
            no_rerank,
            keyword,
            hybrid,
            kind,
            no_tests,
        } => cmd_search(
            query,
            limit,
            language,
            format,
            no_rerank,
            keyword,
            hybrid,
            devctx_search::KindSel {
                kind,
                include_tests: no_tests.then_some(false),
            },
        ),
        Command::Mcp { project, action } => match action {
            None => cmd_mcp(project),
            Some(McpAction::Configure {
                client,
                scope,
                name,
                remove,
                show,
                envs,
            }) => cmd_mcp_configure(client, scope, name, remove, show, envs),
        },
        Command::Remember {
            content,
            title,
            memory_type,
            topic,
            tags,
            scope,
            files,
        } => cmd_remember(content, title, memory_type, topic, tags, scope, files),
        Command::Recall {
            query,
            limit,
            scope,
            repo,
            format,
        } => cmd_recall(query, limit, scope, repo, format),
        Command::MemoryStats => cmd_memory_stats(),
        Command::Memories { action } => match action {
            MemoriesAction::Export { scope, repo } => cmd_memories_export(&scope, repo.as_deref()),
            MemoriesAction::Import {
                file,
                scope,
                dry_run,
            } => cmd_memories_import(&file, scope.as_deref(), dry_run),
            MemoriesAction::BackfillLinks { dry_run, from_text } => {
                cmd_backfill_links(dry_run, from_text)
            }
        },
        Command::MemoryForget { id } => cmd_memory_forget(id),
        Command::MemoryPurge { project, dry_run } => cmd_memory_purge(project, dry_run),
        Command::Migrate {
            from,
            dry_run,
            keep_project,
        } => cmd_migrate(from, dry_run, keep_project),
        Command::Symbol { name, limit } => cmd_symbol(name, limit),
        Command::Context {
            query,
            max_tokens,
            no_memories,
            related,
            no_related,
            hops,
        } => {
            if hops.is_some() && !related && (no_related || !devctx_mcp::state::DEFAULT_RELATED) {
                eprintln!("[devctx] --hops has no effect without --related");
            }
            cmd_context(
                query,
                max_tokens,
                !no_memories,
                devctx_mcp::state::ContextOpts {
                    related: match (related, no_related) {
                        (true, _) => Some(true),
                        (_, true) => Some(false),
                        _ => None,
                    },
                    graph_hops: hops,
                },
            )
        }
        Command::Impact {
            symbol,
            depth,
            min_confidence,
            include_tests,
            include_external,
            max_nodes,
            no_dispatch,
        } => cmd_impact(
            symbol,
            depth,
            devctx_mcp::state::ImpactQuery {
                min_confidence,
                include_tests: include_tests.then_some(true),
                include_external: include_external.then_some(true),
                max_nodes,
                dispatch: no_dispatch.then_some(false),
            },
        ),
        Command::Traverse {
            symbol,
            sym,
            kinds,
            direction,
            depth,
            min_confidence,
            include_tests,
            include_external,
            no_dispatch,
            limit,
            offset,
            json,
        } => cmd_traverse(
            devctx_mcp::state::TraverseQuery {
                symbol,
                sym,
                kinds,
                direction,
                depth: Some(depth),
                min_confidence,
                include_tests: include_tests.then_some(true),
                include_external: include_external.then_some(true),
                dispatch: no_dispatch.then_some(false),
                limit,
                offset,
            },
            json,
        ),
        Command::Map {
            budget,
            focus,
            symbols,
            query,
        } => cmd_map(devctx_mcp::repo_map::RepoMapQuery {
            budget,
            focus_files: focus,
            focus_symbols: symbols,
            query,
            label: None,
        }),
        Command::Skeleton { file } => cmd_skeleton(file),
        Command::PlanStatus { plan, format } => cmd_plan_status(plan, format),
        Command::Routes { method, path } => cmd_routes(method, path),
        Command::Summarize {
            path,
            query,
            tokens,
        } => cmd_summarize(path, query, tokens),
        Command::Api { addr, token } => cmd_api(addr, token),
        Command::Tui { project } => cmd_tui(project),
        Command::Web { addr, no_open } => cmd_web(addr, no_open),
        Command::Serve {
            addr,
            token,
            idle,
            stop,
            central,
        } => {
            if central {
                cmd_serve_central(addr, token, idle, stop)
            } else {
                cmd_serve(addr, token, idle, stop)
            }
        }
        Command::Watch { debounce } => cmd_watch(debounce),
        Command::Hooks { action } => cmd_hooks(action),
        Command::Reindex {
            all,
            projects,
            full,
        } => cmd_reindex(all, projects, full),
        Command::Projects { action } => cmd_projects(action),
    }
}

/// `devctx watch` — re-index saved files until interrupted.
///
/// Complements the post-commit hook rather than replacing it: the hook covers
/// committed work, this covers what you have written but not committed yet.
fn cmd_watch(debounce: u64) -> Result<()> {
    let cfg = load_project()?;
    let root = project_root(&cfg)?;
    watch::run(&cfg, &root, std::time::Duration::from_secs(debounce.max(1)))
}

/// `devctx hooks` — manage the git hooks that keep the index fresh.
fn cmd_hooks(action: HooksAction) -> Result<()> {
    let cfg = load_project()?;
    let root = project_root(&cfg)?;
    match action {
        HooksAction::Install => {
            for path in hooks::install(&root)? {
                println!("Installed {}", path.display());
            }
            println!(
                "This repository now re-indexes itself after a commit, and after \
                 a merge or fast-forward pull."
            );
        }
        HooksAction::Uninstall => {
            if hooks::uninstall(&root)? {
                println!("Removed the DevCtxEngine hooks.");
            } else {
                println!("No DevCtxEngine hook was installed.");
            }
        }
        HooksAction::Status => {
            let status = hooks::status(&root)?;
            for (hook, present) in &status {
                println!(
                    "  {hook:<12} {}",
                    if *present { "installed" } else { "missing" }
                );
            }
            if status.iter().all(|(_, p)| *p) {
                println!("Covered: commits, merges and fast-forward pulls.");
                println!("Not covered: rebase, checkout, reset — re-index by hand there.");
            } else {
                println!("Run `devctx hooks install` to add what is missing (safe to re-run).");
            }
        }
    }
    Ok(())
}

/// `devctx reindex` — re-index projects from the registry.
///
/// Each project is indexed through its own server, so this never takes a second
/// lock on a database another process already owns. One project failing does not
/// stop the rest: the failures are collected and reported at the end.
fn cmd_reindex(all: bool, names: Vec<String>, full: bool) -> Result<()> {
    let targets = reindex_targets(all, names)?;
    if targets.is_empty() {
        println!("Nothing to re-index.");
        return Ok(());
    }

    let mut failed = Vec::new();
    for (name, path) in &targets {
        println!("→ {name} ({})", path.display());
        match reindex_one(path, full) {
            Ok(summary) => println!("  {summary}"),
            Err(e) => {
                eprintln!("  failed: {e}");
                failed.push(name.clone());
            }
        }
    }

    println!(
        "\n{} of {} project(s) re-indexed.",
        targets.len() - failed.len(),
        targets.len()
    );
    if !failed.is_empty() {
        bail!("failed: {}", failed.join(", "));
    }
    Ok(())
}

/// Resolve which projects to re-index: the registry, named ones, or just this one.
fn reindex_targets(all: bool, names: Vec<String>) -> Result<Vec<(String, PathBuf)>> {
    if !all && names.is_empty() {
        let cfg = load_project()?;
        return Ok(vec![(project_name(&cfg), project_root(&cfg)?)]);
    }

    let registered = with_central(|c| c.list(false))?;
    let pick = |v: &serde_json::Value| (field(v, "name"), PathBuf::from(field(v, "path")));
    if all {
        return Ok(registered.iter().map(pick).collect());
    }

    let mut out = Vec::new();
    for name in names {
        let found = registered
            .iter()
            .find(|p| field(p, "name") == name)
            .ok_or_else(|| anyhow::anyhow!("no registered project named `{name}`"))?;
        out.push(pick(found));
    }
    Ok(out)
}

/// Index one project through its server, returning a one-line summary.
fn reindex_one(root: &std::path::Path, full: bool) -> Result<String> {
    let cfg_path = root.join(devctx_core::CONFIG_FILE_NAME);
    let cfg = ProjectConfig::load(&cfg_path)
        .with_context(|| format!("reading {}", cfg_path.display()))?;

    let Some(r) = remote::ensure_cli(&cfg)? else {
        bail!("could not reach or start a server for this project");
    };
    let raw = r.index(full, None)?;
    if let Some(warning) = remote::index_cancelled(&raw) {
        bail!("{warning}");
    }
    compact_after_served_index(&cfg, &r, &raw, full);
    let v: serde_json::Value = serde_json::from_str(&raw).context("parsing the index result")?;
    Ok(format!(
        "{} @ {} — {} files, {} symbols, {} chunks ({} skipped)",
        if v["full_reindex"].as_bool().unwrap_or(false) {
            "full reindex"
        } else {
            "incremental"
        },
        short_commit(&field(&v, "commit")),
        v["files_indexed"].as_u64().unwrap_or(0) + v["files_unchanged"].as_u64().unwrap_or(0),
        num(&v, "symbols"),
        num(&v, "chunks"),
        num(&v, "files_skipped"),
    ))
}

/// `devctx projects` — the central registry.
fn cmd_projects(action: ProjectsAction) -> Result<()> {
    let paths = CentralPaths::resolve().context("resolving the central store location")?;
    // Route through the daemon so concurrent commands don't fight over the
    // single-writer DuckDB file. Falling back to a direct open keeps a lone
    // command working when no daemon can be spawned.
    let remote = devctx_central::client::ensure(&paths);
    let direct = || Central::open().context("opening the central store");

    match action {
        ProjectsAction::Add {
            path,
            name,
            description,
            tags,
            init,
        } => {
            let root = match path {
                Some(p) => p,
                None => std::env::current_dir().context("resolving current directory")?,
            };
            // Resolve against *our* working directory before the path leaves this
            // process: the daemon has its own cwd, so a relative path would
            // otherwise silently register whatever repository it happens to sit in.
            let root = std::fs::canonicalize(&root)
                .with_context(|| format!("resolving {}", root.display()))?;
            // Checked after registering, so the warning is the last thing seen.
            let is_repo = is_git_repo(&root);
            let rec = match &remote {
                Some(r) => r.add(&root, name.as_deref(), &description, &tags, init)?,
                None => project_json(&direct()?.register(&RegisterRequest {
                    root,
                    name,
                    description,
                    tags,
                    create_config: init,
                    now: devctx_central::now_stamp(),
                })?),
            };
            println!(
                "Registered `{}` at {}",
                field(&rec, "name"),
                field(&rec, "path")
            );
            println!(
                "  Model:  {} ({}, {}d)",
                field(&rec, "embed_model"),
                field(&rec, "embed_provider"),
                num(&rec, "embed_dim")
            );
            println!("  Store:  {}", field(&rec, "db_path"));
            if field(&rec, "last_indexed_at").is_empty() {
                println!("  Index:  not indexed yet — run `devctx index` in the repo");
            }
            if !is_repo {
                warn_not_a_repo(&field(&rec, "path"));
            }
            Ok(())
        }

        ProjectsAction::List { all, format } => {
            let projects = match &remote {
                Some(r) => r.list(all)?,
                None => direct()?.list(all)?.iter().map(project_json).collect(),
            };
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&projects)?);
                return Ok(());
            }
            if projects.is_empty() {
                println!("No projects registered (run `devctx projects add`).");
                return Ok(());
            }
            let width = projects
                .iter()
                .map(|p| field(p, "name").len())
                .max()
                .unwrap_or(4);
            for p in &projects {
                let indexed = if field(p, "last_indexed_at").is_empty() {
                    "never indexed".to_string()
                } else {
                    format!(
                        "{} files @ {}",
                        num(p, "file_count"),
                        short_commit(&field(p, "last_commit"))
                    )
                };
                let flag = if p.get("active").and_then(|v| v.as_bool()).unwrap_or(true) {
                    " "
                } else {
                    "-"
                };
                println!(
                    "{flag} {:width$}  {:<12} {:<22} {}",
                    field(p, "name"),
                    field(p, "embed_model"),
                    indexed,
                    field(p, "path")
                );
            }
            Ok(())
        }

        ProjectsAction::Show { name } => {
            let p = match &remote {
                Some(r) => r.show(&name)?,
                None => match direct()?.get(&name)? {
                    Some(rec) => project_json(&rec),
                    None => bail!("no registered project named `{name}`"),
                },
            };
            println!("{}", field(&p, "name"));
            println!("  Path:        {}", field(&p, "path"));
            println!("  Config:      {}", field(&p, "config_path"));
            println!("  Store:       {}", field(&p, "db_path"));
            println!(
                "  Model:       {} ({}, {}d)",
                field(&p, "embed_model"),
                field(&p, "embed_provider"),
                num(&p, "embed_dim")
            );
            if !field(&p, "description").is_empty() {
                println!("  Description: {}", field(&p, "description"));
            }
            if !field(&p, "tags").is_empty() {
                println!("  Tags:        {}", field(&p, "tags"));
            }
            if field(&p, "last_indexed_at").is_empty() {
                println!("  Index:       never indexed");
            } else {
                println!(
                    "  Index:       {} files, {} symbols, {} chunks",
                    num(&p, "file_count"),
                    num(&p, "symbol_count"),
                    num(&p, "chunk_count")
                );
                println!(
                    "  Last:        {} on {}",
                    short_commit(&field(&p, "last_commit")),
                    field(&p, "last_branch")
                );
            }
            println!(
                "  Active:      {}",
                p.get("active").and_then(|v| v.as_bool()).unwrap_or(true)
            );
            Ok(())
        }

        ProjectsAction::Refresh { name } => {
            let rec = match &remote {
                Some(r) => r.refresh(&name)?,
                None => project_json(&direct()?.refresh(&name, &devctx_central::now_stamp())?),
            };
            println!(
                "Refreshed `{}` from {} — model {} ({}d)",
                field(&rec, "name"),
                field(&rec, "config_path"),
                field(&rec, "embed_model"),
                num(&rec, "embed_dim")
            );
            Ok(())
        }

        ProjectsAction::Rm { name, deactivate } => {
            match &remote {
                Some(r) => {
                    r.remove(&name, deactivate)?;
                }
                None => {
                    let c = direct()?;
                    let done = if deactivate {
                        c.deactivate(&name, &devctx_central::now_stamp())?
                    } else {
                        c.remove(&name)?
                    };
                    if !done {
                        bail!("no registered project named `{name}`");
                    }
                }
            }
            let verb = if deactivate { "Deactivated" } else { "Removed" };
            println!("{verb} `{name}` (the repository itself was not touched)");
            Ok(())
        }
    }
}

/// A string field of a registry row, empty when absent.
fn field(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

/// A numeric field of a registry row.
fn num(v: &serde_json::Value, key: &str) -> i64 {
    v.get(key).and_then(|x| x.as_i64()).unwrap_or(0)
}

/// `devctx tui` — open the interactive terminal UI.
fn cmd_tui(project: Option<String>) -> Result<()> {
    note_update();
    let cfg = tui_project(project)?;
    // Route through the server (auto-spawned if needed) so the TUI never opens
    // the DB itself and coexists with other processes. Fall back to local only
    // when no server is available.
    let server = match remote::ensure_cli(&cfg)? {
        Some(r) => {
            let (base, token) = r.into_parts();
            Some(devctx_tui::ServerConn { base, token })
        }
        None => {
            remote::reclaim_db(&cfg);
            None
        }
    };
    devctx_tui::run(cfg, server)
}

/// Whether `init` may download model files now. Never when the configuration
/// says offline; never behind a script's back (`--yes`, or no terminal) unless
/// `--download` was passed; otherwise on an interactive terminal, where the
/// person picked or named the model.
fn may_download(
    offline: devctx_core::config::Offline,
    yes: bool,
    download_flag: bool,
    tty: bool,
) -> bool {
    if offline == devctx_core::config::Offline::True {
        return false;
    }
    download_flag || (!yes && tty)
}

/// Resolve `--model` into an embeddings config, refusing what cannot work.
///
/// A user-defined ONNX model needs its files on disk, and the failure without
/// them arrives later, at the first index. Checking here turns it into a
/// sentence about running `models --download <model>`. When `will_fetch` the
/// missing files are not an error: `model_dir` stays empty and the caller
/// downloads them once the answers are confirmed.
fn choose_model(
    key: &str,
    base: &devctx_core::config::Embeddings,
    will_fetch: bool,
) -> Result<devctx_core::config::Embeddings> {
    let spec = devctx_embed::registry::find_local(key).ok_or_else(|| {
        anyhow!("unknown model `{key}`; run `devctx models` to see what there is")
    })?;
    let mut out = base.clone();
    out.provider = "local".to_string();
    out.model = key.to_string();
    out.model_dir = if spec.builtin.is_some() {
        String::new()
    } else {
        match models::local_dir(key) {
            Some(dir) => dir.to_string_lossy().into_owned(),
            None if will_fetch => String::new(),
            None => bail!(missing_files_message(key)),
        }
    };
    Ok(out)
}

/// Where a model's files stand when `init` is about to write its config.
#[derive(Debug, PartialEq, Eq)]
enum ModelFiles {
    /// Usable: the directory to record (empty for a built-in model).
    Ready(String),
    /// Missing, and `init` may fetch them once the answers are confirmed.
    Fetch,
    /// Missing, and nothing may fetch them: not a config to write.
    Missing,
}

/// Decide what `init` records as `model_dir`. Pure, so the "never an empty
/// one for a model that needs files" rule is tested without a terminal.
fn model_files(
    builtin: bool,
    current_dir: &str,
    on_disk: Option<PathBuf>,
    will_fetch: bool,
) -> ModelFiles {
    if builtin {
        return ModelFiles::Ready(current_dir.to_string());
    }
    if !current_dir.is_empty() {
        return ModelFiles::Ready(current_dir.to_string());
    }
    match on_disk {
        Some(dir) => ModelFiles::Ready(dir.to_string_lossy().into_owned()),
        None if will_fetch => ModelFiles::Fetch,
        None => ModelFiles::Missing,
    }
}

/// The sentence for a user-defined ONNX model whose files are not on disk.
fn missing_files_message(key: &str) -> String {
    format!(
        "`{key}` is a user-defined ONNX model and its files are not on this machine yet. \
         Fetch them with `devctx models --download {key}` and run this again, or pass \
         `--download` to fetch them as part of `init` (not when offline)."
    )
}

/// Make this project's model the machine's default, and the vector space that
/// shared memories live in.
///
/// The first project on a machine is where the decision is actually made, and
/// leaving the central store on its own built-in default is how a machine ends
/// up with repositories indexed one way and their shared memories embedded
/// another — with no error, because the widths agree.
///
/// Only when the central store holds no memories yet: after that, `memory.model`
/// is not a preference but the space existing vectors live in, and changing it
/// would silently strand every one of them.
fn adopt_as_machine_default(embeddings: &devctx_core::config::Embeddings) {
    let Ok(paths) = CentralPaths::resolve() else {
        return;
    };
    let Ok(mut cfg) = devctx_central::CentralConfig::load_or_default(&paths.config) else {
        return;
    };
    let already = cfg.memory.model == embeddings.model;
    // "Are there memories?" decides whether the shared vector space may be
    // repointed, so an unknown answer must count as yes. Reading it can easily
    // fail for a reason that says nothing about the store — the daemon holds
    // the file, most of the time — and treating that as "no memories" repoints
    // the space every existing vector lives in, which is silent and total: the
    // store keeps its 384-wide rows and the next open refuses them.
    let has_memories = match Central::open() {
        Ok(c) => c.memory_stats().map(|s| s.total > 0).unwrap_or(true),
        // Most often: a daemon owns the file. That says nothing about whether
        // the store is empty, so it cannot license repointing it.
        Err(_) => true,
    };

    cfg.defaults.embeddings = embeddings.clone();
    if !already && has_memories {
        eprintln!(
            "note: shared memories are already embedded with `{}`, so that stays the \
             central memory model; this project uses `{}` for its own index. New \
             projects will inherit `{}`.",
            cfg.memory.model, embeddings.model, embeddings.model
        );
    } else {
        cfg.memory.provider = embeddings.provider.clone();
        cfg.memory.model = embeddings.model.clone();
        cfg.memory.model_dir = embeddings.model_dir.clone();
        if !already {
            println!(
                "  set the machine default and shared-memory model to `{}`",
                embeddings.model
            );
        }
    }
    if let Err(e) = cfg.save(&paths.config) {
        eprintln!("warning: could not write {}: {e}", paths.config.display());
    }
}

/// The repository releases are published from.
const RELEASE_REPO: &str = "hector-manny/DevCtxEngine";

/// Print a one-line notice when a newer release exists. Silent otherwise, and
/// silent on failure — see `update_check`.
fn note_update() {
    if let Some(v) = update_check::available(RELEASE_REPO, env!("CARGO_PKG_VERSION")) {
        eprintln!(
            "A newer devctx is available ({v}; this is {}). Update with `devctx update`.",
            env!("CARGO_PKG_VERSION")
        );
    }
}

/// `devctx models` — list what can be embedded with, or fetch one.
fn cmd_models(download: Option<String>) -> Result<()> {
    match download {
        Some(key) => {
            models::download(&key)?;
            Ok(())
        }
        None => {
            let configured = central_defaults().embeddings.model;
            models::list((!configured.is_empty()).then_some(configured.as_str()))
        }
    }
}

/// How many registered projects use each embedding model, commonest first.
///
/// Read from the registry rather than by opening each project: the registry
/// already caches every project's model, and a wizard that opened four
/// databases to print one line would be slow for no reason. It can be stale if
/// someone edited a config by hand — `projects refresh` is the cure.
fn models_in_use() -> Vec<(String, usize)> {
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for (_, model, _) in registry_snapshot() {
        if !model.is_empty() {
            *counts.entry(model).or_default() += 1;
        }
    }
    let mut out: Vec<(String, usize)> = counts.into_iter().collect();
    // Commonest first: the answer someone most likely wants is the one most of
    // their repositories already gave.
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

/// The names of every registered project, for the "copy from" offer.
fn registered_project_names() -> Vec<String> {
    registry_snapshot()
        .into_iter()
        .map(|(name, _, _)| name)
        .collect()
}

/// The registry as `(name, embedding model, config path)`, or empty when it
/// cannot be read.
///
/// Routed through the daemon when one is up. Opening the file directly fails
/// whenever a daemon holds it — which is most of the time — and every caller
/// here treats failure as "nothing registered", so the questions that depend on
/// the registry silently vanished exactly when the machine had projects to
/// report.
fn registry_snapshot() -> Vec<(String, String, String)> {
    let field = |v: &serde_json::Value, k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    if let Ok(paths) = CentralPaths::resolve() {
        if let Some(client) = devctx_central::client::ensure(&paths) {
            if let Ok(list) = client.list(false) {
                return list
                    .iter()
                    .map(|p| {
                        (
                            field(p, "name"),
                            field(p, "embed_model"),
                            field(p, "config_path"),
                        )
                    })
                    .collect();
            }
        }
    }
    match Central::open().and_then(|c| c.list(false)) {
        Ok(ps) => ps
            .into_iter()
            .map(|p| (p.name, p.embed_model, p.config_path))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// The groups already in use, with how many repositories each holds.
///
/// Read from each project's config, not the registry: the registry caches the
/// model but not the group.
fn groups_in_use() -> Vec<(String, usize)> {
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for (_, _, config_path) in registry_snapshot() {
        let Ok(cfg) = ProjectConfig::load(std::path::Path::new(&config_path)) else {
            continue;
        };
        if !cfg.project.group.is_empty() {
            *counts.entry(cfg.project.group).or_default() += 1;
        }
    }
    let mut out: Vec<(String, usize)> = counts.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

/// The machine's default embeddings and reranking for a new project.
///
/// Read straight from the central config file rather than through the daemon:
/// `init` runs before any project exists, and needing a daemon up to create one
/// would be a circular requirement. A machine with no central config yet falls
/// back to the built-in defaults, which is the correct answer for a first run.
fn central_defaults() -> devctx_central::Defaults {
    CentralPaths::resolve()
        .ok()
        .and_then(|p| devctx_central::CentralConfig::load_or_default(&p.config).ok())
        .map(|c| c.defaults)
        .unwrap_or_default()
}

/// Which project the TUI opens on.
///
/// Refusing to start outside a repository is the wrong answer for a UI whose
/// whole job is browsing what is registered: the projects view, the memories
/// view and the global scope selector are all reachable once it is up, and any
/// project will do as an entry point. So a bare `devctx tui` from a home
/// directory opens the registry's project rather than erroring, and says which
/// one it picked.
fn tui_project(project: Option<String>) -> Result<ProjectConfig> {
    if let Some(name) = project {
        let root = devctx_mcp::state::resolve_project_root(&name).map_err(|e| anyhow!(e))?;
        return ProjectConfig::load(&root.join(devctx_core::CONFIG_FILE_NAME))
            .with_context(|| format!("loading project at {}", root.display()));
    }
    if let Ok(cfg) = load_project() {
        return Ok(cfg);
    }

    let paths = CentralPaths::resolve().context("resolving the central store location")?;
    let registered: Vec<String> = match devctx_central::client::ensure(&paths) {
        Some(c) => c
            .list(false)?
            .iter()
            .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(String::from))
            .collect(),
        None => Central::open()?
            .list(false)?
            .into_iter()
            .map(|p| p.name)
            .collect(),
    };
    let Some(first) = registered.first() else {
        bail!("no DevCtxEngine project here and none registered (run `devctx init` first)");
    };
    if registered.len() > 1 {
        eprintln!(
            "No project here; opening `{first}`. Others: {}. Switch with F4 or --project.",
            registered[1..].join(", ")
        );
    }
    let root = devctx_mcp::state::resolve_project_root(first).map_err(|e| anyhow!(e))?;
    ProjectConfig::load(&root.join(devctx_core::CONFIG_FILE_NAME))
        .with_context(|| format!("loading project at {}", root.display()))
}

/// `devctx api` — serve the HTTP REST API.
fn cmd_api(addr: String, token: Option<String>) -> Result<()> {
    let cfg = load_project()?;
    let socket = addr
        .parse()
        .with_context(|| format!("invalid --addr `{addr}`"))?;
    let token = token.or_else(|| std::env::var("DEVCTX_API_TOKEN").ok());
    remote::reclaim_db(&cfg); // take over the DB from any auto-spawned daemon
    remote::write_serve_file(&cfg, socket, token.as_deref())?;
    let result = devctx_api::run_blocking(cfg.clone(), socket, token, None);
    remote::remove_own_serve_file(&cfg);
    result
}

/// `devctx serve` — the long-lived owner of the DB. Advertises itself in a
/// discovery file so other `devctx` commands route through it (no lock fights).
fn cmd_serve(addr: String, token: Option<String>, idle: u64, stop: bool) -> Result<()> {
    let cfg = load_project()?;
    if stop {
        return remote::stop_server(&cfg);
    }
    // A person typing `devctx serve` means "this one, now": replace whatever
    // is advertised. An auto-spawned server must never do that — it is spawned
    // precisely because nothing answered, and if something is alive after all
    // (busy, mid-index) killing it would turn a slow server into a dead one.
    // Left to fail on the lock instead, it reports the owner in `serve.log`.
    let autospawned = std::env::var_os(remote::AUTOSPAWN_ENV).is_some();
    // Meant for this process only: grandchildren (a hook's `devctx index`, an
    // MCP's own spawns) must not read themselves as auto-spawned.
    std::env::remove_var(remote::AUTOSPAWN_ENV);
    if !autospawned {
        remote::reclaim_db(&cfg);
    }
    let socket: SocketAddr = addr
        .parse()
        .with_context(|| format!("invalid --addr `{addr}`"))?;
    let token = token.or_else(|| std::env::var("DEVCTX_API_TOKEN").ok());

    let idle = (idle > 0).then(|| std::time::Duration::from_secs(idle));
    // Advertise only once the store is open and the port bound: a process that
    // dies on the lock must not leave a `serve.json` pointing at nothing.
    let advertise = {
        let cfg = cfg.clone();
        let token = token.clone();
        move || {
            remote::write_serve_file(&cfg, socket, token.as_deref())?;
            println!("DevCtxEngine server (owns the DB) → http://{socket}");
            println!(
                "Other `devctx` commands will route through it while it runs. Ctrl-C to stop."
            );
            Ok(())
        }
    };
    // A watchdog that ends the process (idle, or a stop that could not unwind)
    // never returns here, so the advertisement is withdrawn through this hook.
    let withdraw = {
        let cfg = cfg.clone();
        move || remote::remove_own_serve_file(&cfg)
    };
    let result =
        devctx_api::run_blocking_ready(cfg.clone(), socket, token, idle, advertise, withdraw);
    // Only if it is still ours: a server that failed to bind must not delete
    // the file belonging to the healthy one that beat it to the port.
    remote::remove_own_serve_file(&cfg);
    result
}

/// `devctx serve --central` — the single owner of the central store.
///
/// Unlike a project server this is a singleton: the central database is shared
/// by every project, and DuckDB permits one writing process per file. Binding a
/// second one is therefore refused rather than raced.
fn cmd_serve_central(addr: String, token: Option<String>, idle: u64, stop: bool) -> Result<()> {
    let paths = CentralPaths::resolve().context("resolving the central store location")?;
    if stop {
        return Ok(devctx_central::client::stop(&paths)?);
    }
    if devctx_central::client::discover(&paths).is_some() {
        bail!(
            "a central daemon is already running for {} (stop it with \
             `devctx serve --central --stop`)",
            paths.dir.display()
        );
    }

    // `--addr` defaults to the project-server port, which would be wrong here;
    // when it is left at that default, use the per-home address instead.
    let addr = if addr == DEFAULT_ADDR {
        devctx_central::client::default_addr(&paths)
    } else {
        addr
    };
    let socket: SocketAddr = addr
        .parse()
        .with_context(|| format!("invalid --addr `{addr}`"))?;
    let token = token.or_else(|| std::env::var("DEVCTX_API_TOKEN").ok());

    let central = match Central::open() {
        Ok(c) => c,
        Err(e) => return central_open_failed(&paths, anyhow::Error::from(e)),
    };
    println!("DevCtxEngine central store → http://{addr}");
    println!("  Database: {}", paths.db.display());
    println!("  Config:   {}", paths.config.display());
    println!("Registry commands will route through it while it runs. Ctrl-C to stop.");

    let idle = (idle > 0).then(|| std::time::Duration::from_secs(idle));
    // Written from inside, once the port is bound: `bind_near` may have moved
    // past a taken one, and the file has to name where the daemon actually is.
    let announce_paths = paths.clone();
    let announce_token = token.clone();
    let exit_paths = paths.clone();
    let result = devctx_api::central::run_blocking(
        central,
        socket,
        token,
        idle,
        move |bound| {
            let _ = devctx_central::client::write_serve_file(
                &announce_paths,
                bound,
                announce_token.as_deref(),
            );
        },
        // The idle exit ends in `_exit`: the advertisement goes first.
        move || devctx_central::client::remove_own_serve_file(&exit_paths),
    );
    devctx_central::client::remove_own_serve_file(&paths);
    result
}

/// How long a central daemon that lost the lock waits for the winner to
/// advertise itself before the lock counts as someone else's problem.
const CENTRAL_RACE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The central store would not open. When it is the lock and another central
/// daemon is (or comes up within [`CENTRAL_RACE_WAIT`] as) the advertised one,
/// this process simply lost a start-up race — several `index` runs on one
/// `DEVCTX_HOME` spawn several daemons — so it says that in one line and ends
/// quietly. Anything else is the error it always was.
fn central_open_failed(paths: &CentralPaths, e: anyhow::Error) -> Result<()> {
    let text = format!("{e:#}");
    if remote::is_lock_error(&text) {
        let deadline = std::time::Instant::now() + CENTRAL_RACE_WAIT;
        loop {
            if devctx_central::client::discover(paths).is_some() {
                eprintln!(
                    "another central daemon is running for {}; this one exits",
                    paths.dir.display()
                );
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    Err(e.context("opening the central store"))
}

/// `devctx web` — serve the web dashboard (call-graph + memories) locally.
fn cmd_web(addr: String, no_open: bool) -> Result<()> {
    let (cfg, workspace) = match load_project() {
        Ok(cfg) => (cfg, None),
        // Not inside a project: a workspace root is still servable through one of its members.
        Err(e) => {
            let (cfg, note) = resolve_workspace_project(&e)?;
            (cfg, Some(note))
        }
    };
    if let Some(note) = &workspace {
        let plans = devctx_core::plans::resolve_plans_root(
            project_root(&cfg).ok().as_deref(),
            None,
            !cfg.project.group.trim().is_empty(),
            devctx_mcp::state::home_dir().as_deref(),
        );
        println!("{}", note.banner(&plans.root));
    }
    // A running server (incl. an auto-spawned one) already serves the dashboard
    // and owns the DB — reuse it instead of trying to bind a second owner.
    if let Some(url) = remote::running_server_url(&cfg) {
        println!("Reusing the running server → {url}");
        if workspace.is_some() {
            println!(
                "The plans root is decided by that process; if it predates this version it still \
                 shows the member's own plans/ — `devctx serve --stop` and run `devctx web` again."
            );
        }
        if !no_open {
            open_browser(&url);
        }
        return Ok(());
    }
    let socket = addr
        .parse()
        .with_context(|| format!("invalid --addr `{addr}`"))?;
    let url = format!("http://{addr}");
    println!("DevCtxEngine dashboard → {url}");
    if !no_open {
        // Best-effort: open the default browser; ignore failures (headless/CI).
        open_browser(&url);
    }
    // Advertise so other commands (TUI/CLI) discover and route to this server.
    remote::reclaim_db(&cfg);
    remote::write_serve_file(&cfg, socket, None)?;
    // No token: the dashboard runs locally and needs unauthenticated access.
    let result = devctx_api::run_blocking(cfg.clone(), socket, None, None);
    remote::remove_own_serve_file(&cfg);
    result
}

/// How a project was found from a directory that is not inside one.
struct WorkspaceNote {
    cwd: PathBuf,
    /// The group the descent bound, `None` when a single project sits under `cwd`.
    group: Option<String>,
    /// The member that is served.
    project: String,
}

impl WorkspaceNote {
    fn banner(&self, plans_root: &std::path::Path) -> String {
        match &self.group {
            Some(group) => format!(
                "Workspace {} (group {group}): plans from {}, code and memories from {}",
                self.cwd.display(),
                plans_root.display(),
                self.project
            ),
            None => format!(
                "Workspace {}: serving {}, the only DevCtxEngine project under it (plans from {})",
                self.cwd.display(),
                self.project,
                plans_root.display()
            ),
        }
    }
}

/// The member of a group that stands for it: the most recently indexed one, on the reasoning
/// that it is the repository actually being worked on. Shared by `devctx mcp` and `devctx web`.
fn default_member(members: &[devctx_mcp::state::ProjectRow]) -> &devctx_mcp::state::ProjectRow {
    members
        .iter()
        .max_by_key(|m| m.last_indexed_at)
        .expect("a group has members")
}

/// The config of a registered project, with the path in the error.
fn load_member_config(row: &devctx_mcp::state::ProjectRow) -> Result<ProjectConfig> {
    ProjectConfig::load(&row.path.join(devctx_core::CONFIG_FILE_NAME))
        .with_context(|| format!("loading project at {}", row.path.display()))
}

/// `devctx web` outside any project: the same descent `devctx mcp` does over the registry.
/// One project under the cwd, or a group of them (served through its default member), works;
/// anything else fails with the reason, appended to why the walk upwards found nothing.
fn resolve_workspace_project(not_found: &anyhow::Error) -> Result<(ProjectConfig, WorkspaceNote)> {
    let cwd = std::env::current_dir().context("resolving current directory")?;
    match devctx_mcp::state::resolve_under(&cwd) {
        devctx_mcp::state::Resolution::Single(row) => {
            let cfg = load_member_config(&row)?;
            Ok((
                cfg,
                WorkspaceNote {
                    cwd,
                    group: None,
                    project: row.name,
                },
            ))
        }
        devctx_mcp::state::Resolution::Group { name, members } => {
            let default = default_member(&members);
            let cfg = load_member_config(default)?;
            let project = default.name.clone();
            Ok((
                cfg,
                WorkspaceNote {
                    cwd,
                    group: Some(name),
                    project,
                },
            ))
        }
        other => bail!(
            "{not_found}\n{}",
            devctx_mcp::state::why_unbound(&cwd, &other)
        ),
    }
}

/// Best-effort open of a URL in the platform browser.
fn open_browser(url: &str) {
    #[cfg(target_os = "linux")]
    let cmd = "xdg-open";
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(target_os = "windows")]
    let cmd = "explorer";
    let _ = std::process::Command::new(cmd)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// `devctx mcp` — run the MCP server over stdio.
fn cmd_mcp(project: Option<PathBuf>) -> Result<()> {
    // Checked once, off the startup path: this used to run inline, right here,
    // before the server ever started serving — a network round-trip (up to the
    // 4s timeout in `update_check::fetch_latest`) sitting directly on top of
    // every MCP client's `initialize` handshake. A client that gives up on a
    // slow handshake never gets a second try. The answer changes at most
    // daily and nothing here branches on it, so it can arrive whenever the
    // network answers: a background thread that sets the same environment
    // variable once it knows, read lazily by `list_projects` (`state.rs:2066`)
    // exactly as before — the only change is *when* the network call happens.
    std::thread::spawn(|| {
        if let Some(v) = update_check::available(RELEASE_REPO, env!("CARGO_PKG_VERSION")) {
            std::env::set_var("DEVCTX_UPDATE_AVAILABLE", v);
        }
    });
    // Registering this server globally is the normal thing to do, and it means
    // the client launches it from whatever directory it happens to be in —
    // usually the user's home, which is inside no repository at all. Refusing to
    // start there would reach the user as a bare transport error, so instead the
    // server comes up unbound and says which projects exist.
    // Precedence, most explicit first:
    //   1. `--project` — the user named a root, nothing may override it.
    //   2. the walk upwards — the working directory is inside a repository.
    //   3. the descent — the working directory *contains* registered projects,
    //      which is what a multi-repository workspace root looks like.
    //   4. unbound, explaining what was found and why it was not enough.
    let explicit = match &project {
        Some(root) => Some(
            ProjectConfig::load(&root.join(devctx_core::CONFIG_FILE_NAME))
                .with_context(|| format!("loading project at {}", root.display()))?,
        ),
        None => None,
    };
    let cfg = match explicit {
        Some(cfg) => Some(cfg),
        None => load_project().ok(),
    };

    let binding = match cfg {
        Some(cfg) => devctx_mcp::Binding::Project(std::sync::Arc::new(mcp_backend(cfg))),
        None => {
            let cwd = std::env::current_dir().unwrap_or_default();
            match devctx_mcp::state::resolve_under(&cwd) {
                devctx_mcp::state::Resolution::Single(row) => {
                    let cfg = load_member_config(&row)?;
                    eprintln!(
                        "Bound to project {} — the only DevCtxEngine project under {}",
                        row.name,
                        cwd.display()
                    );
                    devctx_mcp::Binding::Project(std::sync::Arc::new(mcp_backend(cfg)))
                }
                devctx_mcp::state::Resolution::Group { name, members } => {
                    // Open only the default member here. The others are opened
                    // lazily, when a call actually points at one.
                    let default = default_member(&members);
                    let cfg = load_member_config(default)?;
                    eprintln!(
                        "Bound to group {} ({} projects, default {}) — resolved from {}",
                        name,
                        members.len(),
                        default.name,
                        cwd.display()
                    );
                    let default_name = default.name.clone();
                    devctx_mcp::Binding::Group {
                        name,
                        default: std::sync::Arc::new(mcp_backend(cfg)),
                        default_name,
                        members,
                    }
                }
                other => {
                    eprintln!(
                        "Starting DevCtxEngine MCP server (stdio, no project bound): {}",
                        devctx_mcp::state::why_unbound(&cwd, &other)
                    );
                    devctx_mcp::Binding::None
                }
            }
        }
    };

    devctx_mcp::run_stdio_bound(
        binding,
        std::sync::Arc::new(|root: &std::path::Path| {
            let cfg = ProjectConfig::load(&root.join(devctx_core::CONFIG_FILE_NAME))
                .map_err(|e| format!("loading project at {}: {e}", root.display()))?;
            Ok(mcp_backend(cfg))
        }),
    )
}

/// A tool backend for one project.
///
/// The MCP never owns the database: it routes to the project's server and
/// finds or starts it on the first tool call, not here. Opening the store as a
/// fallback is what used to make one MCP hold the DuckDB lock for the whole
/// session whenever the server could not be reached.
fn mcp_backend(cfg: ProjectConfig) -> devctx_mcp::Backend {
    let name = if cfg.project.name.is_empty() {
        "default".to_string()
    } else {
        cfg.project.name.clone()
    };
    let path = cfg.project.path.clone();
    let for_connect = cfg.clone();
    let connect: devctx_mcp::Connector =
        std::sync::Arc::new(move || match remote::ensure_checked(&for_connect) {
            Ok(r) => {
                let (base, token) = r.into_parts();
                eprintln!("DevCtxEngine MCP → routing to {base}");
                Ok(devctx_mcp::ServerConn { base, token })
            }
            Err(e) => Err(format!(
                "no devctx server for {name}: {e}. Try `devctx serve` in {path}"
            )),
        });
    devctx_mcp::backend_for(&cfg, connect)
}

/// `devctx mcp configure` — register DevCtxEngine as an MCP server in an AI client.
fn cmd_mcp_configure(
    client: McpClient,
    scope: Scope,
    name: String,
    remove: bool,
    show: bool,
    envs: Vec<String>,
) -> Result<()> {
    let cfg = load_project()?;
    let project_root = project_root(&cfg)?;
    let exe = devctx_core::self_exe().context("resolving the devctx binary path")?;
    mcp_configure::run(&Options {
        client,
        scope,
        name,
        project_root,
        exe,
        envs,
        remove,
        show,
    })
}

/// The wire name of a scope, as `/remember` expects it.
fn scope_name(scope: MemoryScope) -> &'static str {
    match scope {
        MemoryScope::Local => "local",
        MemoryScope::Group => "group",
        MemoryScope::Global => "global",
        // `all` is a recall filter, not a place to write to; the server treats
        // anything it does not recognize as local, and so do we, explicitly.
        MemoryScope::All => "local",
    }
}

/// Link a memory that was stored centrally to this repository's call graph.
///
/// Best-effort throughout: the memory is already saved, and a project whose
/// store cannot be opened — because a server holds it, because the repository
/// was never indexed — loses only the shortcut from symbol to decision.
fn link_shared_memory(
    cfg: &ProjectConfig,
    id: String,
    content: &str,
    files: &str,
    repo: &str,
    branch: &str,
) {
    if id.is_empty() || files.is_empty() {
        return;
    }
    let Ok(embedder) = build_embedder(cfg) else {
        return;
    };
    let Ok(store) = open_store(cfg, embedder.dimension()) else {
        return;
    };
    devctx_memory::links::link_memory(
        &store,
        &devctx_store::Memory {
            id,
            content: content.to_string(),
            files: files.to_string(),
            repo: repo.to_string(),
            branch: branch.to_string(),
            ..Default::default()
        },
    );
}

/// `devctx remember` — save a memory.
fn cmd_remember(
    content: String,
    title: Option<String>,
    memory_type: String,
    topic: Option<String>,
    tags: Option<String>,
    scope: MemoryScope,
    files: Option<String>,
) -> Result<()> {
    let cfg = load_project()?;
    let files = files.unwrap_or_default();

    // A shared memory — group or global — belongs to the central store, which
    // only the daemon may write, so this path never touches a project database.
    if scope == MemoryScope::Group && cfg.project.group.is_empty() {
        bail!(
            "this project declares no group; set `project.group` in {} or use \
             `--scope global`",
            cfg.project.name
        );
    }
    let group = if scope == MemoryScope::Group {
        cfg.project.group.clone()
    } else {
        String::new()
    };
    // A running server owns this project's database, and it is also the process
    // that can link the memory to the code — so hand it the whole job, scope and
    // all, rather than doing the central half here and then failing to open a
    // store something else holds. Found by smoke test: the link was skipped in
    // silence whenever a server happened to be up, which is the normal case.
    if let Some(r) = remote::ensure_cli(&cfg)? {
        println!(
            "{}",
            r.remember(
                &content,
                title.as_deref().unwrap_or(""),
                &memory_type,
                topic.as_deref().unwrap_or(""),
                tags.as_deref().unwrap_or(""),
                &files,
                scope_name(scope),
            )?
        );
        return Ok(());
    }

    if scope != MemoryScope::Local {
        // Provenance must never be blank: a directory that is not a git repo
        // still belongs to a named project, and "which project taught me this"
        // is the whole point of recording it.
        let project = project_name(&cfg);
        let (repo, branch) = repo_branch(&cfg);
        let repo = if repo.is_empty() {
            project.clone()
        } else {
            repo
        };
        let out = with_central(|c| {
            c.remember(
                &content,
                title.as_deref().unwrap_or(""),
                &memory_type,
                topic.as_deref().unwrap_or(""),
                tags.as_deref().unwrap_or(""),
                &project,
                &repo,
                &branch,
                &group,
                &files,
            )
        })?;
        // The memory lives centrally; its link to this repository's code does
        // not — see `devctx_memory::links`.
        link_shared_memory(&cfg, field(&out, "id"), &content, &files, &repo, &branch);
        let tier = if group.is_empty() {
            "global".to_string()
        } else {
            format!("group:{group}")
        };
        println!(
            "{}: {} — {} [{tier}]",
            field(&out, "status"),
            field(&out, "id"),
            title_or_untitled(&field(&out, "title")),
        );
        return Ok(());
    }

    let embedder = build_embedder(&cfg)?;
    let store = open_store(&cfg, embedder.dimension())?;

    let req = RememberRequest {
        title: title.unwrap_or_default(),
        content,
        memory_type,
        project: project_name(&cfg),
        topic_key: topic.unwrap_or_default(),
        tags: tags.unwrap_or_default(),
        files,
        repo: repo_branch(&cfg).0,
        branch: repo_branch(&cfg).1,
        now: now_epoch(),
        ..Default::default()
    };
    let res = remember(&store, embedder.as_ref(), &req)?;
    devctx_memory::links::link_memory(&store, &res.memory);
    let title = if res.memory.title.is_empty() {
        "(untitled)"
    } else {
        &res.memory.title
    };
    println!("{:?}: {} — {}", res.status, res.memory.id, title);
    Ok(())
}

/// `devctx recall` — recall memories relevant to a query.
///
/// With both scopes the two result lists are fused **by rank**: the project and
/// the central store may embed with different models, so their similarity scores
/// are not on comparable scales.
fn cmd_recall(
    query: String,
    limit: usize,
    scope: MemoryScope,
    repo: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_project()?;

    let wants = |t: MemoryScope| scope == t || scope == MemoryScope::All;

    let global: Vec<serde_json::Value> = if wants(MemoryScope::Global) {
        with_central(|c| c.recall(&query, limit, repo.as_deref()))?
    } else {
        Vec::new()
    };

    // The group tier only exists for a repository that declares one; for a
    // standalone repo `--scope all` stays the two-tier search it was.
    let group: Vec<serde_json::Value> =
        if wants(MemoryScope::Group) && !cfg.project.group.is_empty() {
            let g = cfg.project.group.clone();
            with_central(|c| c.recall_scoped(&query, limit, repo.as_deref(), Some(&g)))?
        } else {
            Vec::new()
        };

    let local = if wants(MemoryScope::Local) {
        local_recall(&cfg, &query, limit)?
    } else {
        Vec::new()
    };

    let hits = fuse_memory_lists(vec![local, group, global], limit);
    if format == OutputFormat::Json {
        // Always an object, even with nothing in it. The group fan-out parses
        // this; a bare "No memories." would come back as a parse failure and be
        // reported as the member being broken.
        let memories: Vec<&serde_json::Value> = hits.iter().map(|(h, _)| h).collect();
        println!("{}", serde_json::json!({ "memories": memories }));
        return Ok(());
    }
    if hits.is_empty() {
        println!("No memories.");
        return Ok(());
    }
    for (h, origin) in &hits {
        println!(
            "[{origin}] {} — {}",
            field(h, "type"),
            title_or_untitled(&field(h, "title"))
        );
        println!("        {}", snippet(&field(h, "content"), 100));
    }
    Ok(())
}

/// The memories out of a recall payload, accepting either the object the
/// server returns or a bare array. Neither shape should be assumed: this exact
/// mismatch silently emptied local recall.
///
/// A shape that is neither of those is an error, not an empty result. It used
/// to fall through to `unwrap_or_default()`, so a payload nobody had seen
/// before — a stale server answering `{"hits": [...]}`, an error body that
/// slipped past the transport layer, a bare string — read exactly like a
/// project with no memories. An empty `memories: []` is still a legitimate
/// answer and stays `Ok(vec![])`; anything else the caller has to see.
fn memories_of(v: &serde_json::Value) -> Result<Vec<serde_json::Value>> {
    match v {
        serde_json::Value::Array(a) => Ok(a.clone()),
        serde_json::Value::Object(_) => match v.get("memories") {
            Some(serde_json::Value::Array(a)) => Ok(a.clone()),
            Some(other) => {
                bail!("recall answered with a `memories` field that is not an array: {other}")
            }
            None => bail!("recall answered with no `memories` field at all: {v}"),
        },
        other => bail!(
            "recall answered with a shape that is neither an array nor an object with \
             `memories`: {other}"
        ),
    }
}

/// Recall a project's own memories, routing through its server when one is
/// running so no second process takes the DuckDB lock.
fn local_recall(cfg: &ProjectConfig, query: &str, limit: usize) -> Result<Vec<serde_json::Value>> {
    if let Some(r) = remote::ensure_cli(cfg)? {
        let raw = r.recall(query, limit)?;
        let parsed: serde_json::Value = serde_json::from_str(&raw).context("parsing recall")?;
        // The endpoint answers `{"memories": [...]}`. This used to read it as a
        // bare array, so `as_array()` was always None and every recall made
        // while a server was running reported no local memories at all — for a
        // project that had sixteen of them.
        return memories_of(&parsed).context("reading the local server's recall answer");
    }
    let embedder = build_embedder(cfg)?;
    let store = open_store(cfg, embedder.dimension())?;
    Ok(recall(
        &store,
        embedder.as_ref(),
        &RecallQuery {
            query,
            project: Some(&project_name(cfg)),
            repo: None,
            limit,
        },
    )?
    .iter()
    .map(|h| {
        serde_json::json!({
            "id": h.memory.id, "title": h.memory.title, "content": h.memory.content,
            "type": h.memory.memory_type, "tags": h.memory.tags, "repo": h.memory.repo,
            "score": h.score,
        })
    })
    .collect())
}

/// Open the central store — through the daemon when one is reachable, directly
/// otherwise — and run `f` against it.
fn with_central<T>(
    f: impl FnOnce(&devctx_central::CentralClient) -> devctx_central::Result<T>,
) -> Result<T> {
    let paths = CentralPaths::resolve().context("resolving the central store location")?;
    match devctx_central::client::ensure(&paths) {
        Some(r) => Ok(f(&r)?),
        None => bail!(
            "no central daemon and one could not be started; run \
             `devctx serve --central` (store: {})",
            paths.db.display()
        ),
    }
}

fn title_or_untitled(title: &str) -> String {
    if title.is_empty() {
        "(untitled)".to_string()
    } else {
        title.to_string()
    }
}

/// Fuse local, group and global recall results by rank, tagging each with its
/// origin. Callers pass the lists in that order.
fn fuse_memory_lists(
    lists: Vec<Vec<serde_json::Value>>,
    limit: usize,
) -> Vec<(serde_json::Value, &'static str)> {
    let origins = ["local", "group", "global"];
    let tagged: Vec<Vec<(serde_json::Value, &'static str)>> = lists
        .into_iter()
        .enumerate()
        .map(|(i, list)| {
            let origin = origins.get(i).copied().unwrap_or("local");
            list.into_iter().map(|v| (v, origin)).collect()
        })
        .collect();
    devctx_core::fuse_by_rank(tagged, |(v, _)| field(v, "id"), limit)
}

/// The short repo name and branch for the active project, empty when not a repo.
fn repo_branch(cfg: &ProjectConfig) -> (String, String) {
    let root = if cfg.project.path.is_empty() {
        std::path::PathBuf::from(".")
    } else {
        std::path::PathBuf::from(&cfg.project.path)
    };
    match devctx_index::GitRepo::open(&root) {
        Ok(git) => (git.short_name(), git.state().branch),
        Err(_) => (String::new(), String::new()),
    }
}

/// `devctx impact` — show the blast radius of a symbol.
/// `devctx memories backfill-links` — link memories saved before the junction.
///
/// Routed through the project server, which owns both the store the links are
/// written into and the client for the shared memories that need linking.
fn cmd_backfill_links(dry_run: bool, from_text: bool) -> Result<()> {
    let cfg = load_project()?;
    let Some(r) = remote::ensure_cli(&cfg)? else {
        bail!(
            "backfilling needs this project's server; start one with `devctx serve` \
             (or run any indexing command, which spawns it)"
        );
    };
    let raw = r.backfill_links(dry_run, from_text)?;
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
    let n = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);

    if dry_run {
        println!("Dry run — nothing was written.");
    }
    println!(
        "Examined {} memories ({} of this project, {} shared).",
        n("examined"),
        v.pointer("/sources/local")
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
        v.pointer("/sources/shared")
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
    );
    // A dry run stops before linking, so it has no symbol counts to give.
    // Printing them as zero would read as "matched, but nothing linkable" —
    // the opposite of what a dry run is saying.
    if dry_run {
        println!(
            "  {} name a file this repository indexes and would be linked.",
            n("matched"),
        );
    } else {
        println!(
            "  {} name a file this repository indexes; {} of those gained symbol \
             links ({} rows).",
            n("matched"),
            n("linked_with_symbols"),
            n("rows_written"),
        );
        // Reported separately because it is the weaker derivation: a path read
        // out of a sentence, not one anybody stated. Folding it into the total
        // would hide how much of the sweep rests on it.
        if n("linked_from_text") > 0 {
            println!(
                "  Of those, {} were matched from the memory's own text rather \
                 than a `files` field.",
                n("linked_from_text"),
            );
        }
    }
    // The two skip counts mean different things, and collapsing them would hide
    // the one that is actionable: files belonging to another repository are
    // expected, while memories with no files at all are the gap a second pass
    // over their text would close.
    println!(
        "  Skipped: {} name no file this repository has{}, {} name only files \
         this repository does not index.",
        n("skipped_no_files"),
        if from_text { "" } else { " (try --from-text)" },
        n("skipped_not_in_this_repo"),
    );
    Ok(())
}

/// `devctx symbol` — a symbol's definition and code.
fn cmd_symbol(name: String, limit: usize) -> Result<()> {
    let cfg = load_project()?;
    let raw = match remote::ensure_cli(&cfg)? {
        Some(r) => r.read_symbol(&name, limit)?,
        None => {
            let store = open_store(&cfg, configured_dimension(&cfg))?;
            // The same answer as the tool (symbol graph or 0.9.0 path,
            // branch fallback, warnings, suggestions/external on a miss).
            let v = devctx_mcp::state::read_symbol_at(
                &store,
                &project_root(&cfg)?,
                cfg.indexing.default_branch(),
                &name,
                limit,
            )
            .map_err(|e| anyhow!(e))?;
            print_read_symbol(&name, &v);
            return Ok(());
        }
    };
    println!("{raw}");
    Ok(())
}

/// Human output of a `read_symbol` answer: notes on stderr, definitions (or
/// the miss with its suggestions or external call sites) on stdout.
fn print_read_symbol(name: &str, v: &serde_json::Value) {
    let s = |v: &serde_json::Value, k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    if let Some(why) = v
        .get("branch_fallback")
        .and_then(|f| f.get("why"))
        .and_then(|w| w.as_str())
    {
        eprintln!("· branch_fallback: {why}");
    }
    if let Some(w) = v.get("warning").and_then(|w| w.as_str()) {
        eprintln!("· warning: {w}");
    }
    let defs = v
        .get("definitions")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    if defs.is_empty() {
        println!("No definition of `{name}` is indexed.");
        if v.get("external").and_then(|e| e.as_bool()) == Some(true) {
            println!("{}", s(v, "next_step"));
        }
        let sugg: Vec<String> = v
            .get("suggestions")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if !sugg.is_empty() {
            println!("Did you mean: {}", sugg.join(", "));
        }
        return;
    }
    for d in &defs {
        let shown = d
            .get("qualified")
            .and_then(|q| q.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| s(d, "symbol"));
        println!(
            "\n{} ({}) — {}:{}-{}",
            shown,
            s(d, "type"),
            s(d, "file"),
            d.get("start_line").and_then(|x| x.as_i64()).unwrap_or(0),
            d.get("end_line").and_then(|x| x.as_i64()).unwrap_or(0),
        );
        println!("{}", s(d, "code"));
    }
}

/// `devctx context` — one budgeted brief for a question.
///
/// Always routed through the server when one is up: the brief needs the
/// embedder, the central store and this project's graph at once, and the server
/// is the process that already holds all three.
fn cmd_context(
    query: String,
    max_tokens: usize,
    include_memories: bool,
    opts: devctx_mcp::state::ContextOpts,
) -> Result<()> {
    let cfg = load_project()?;
    let Some(r) = remote::ensure_cli(&cfg)? else {
        bail!(
            "`context` needs this project's server; start one with `devctx serve` \
             (or run any indexing command, which spawns it)"
        );
    };
    println!(
        "{}",
        r.build_context(
            &query,
            max_tokens,
            include_memories,
            &devctx_search::KindSel::default(),
            &opts,
        )?
    );
    Ok(())
}

fn cmd_impact(symbol: String, depth: usize, q: devctx_mcp::state::ImpactQuery) -> Result<()> {
    let cfg = load_project()?;
    let json: serde_json::Value = match remote::ensure_cli(&cfg)? {
        Some(r) => serde_json::from_str(&r.impact(&symbol, depth, &q)?)?,
        None => {
            let store = open_store(&cfg, configured_dimension(&cfg))?;
            // The same answer as the tool: symbol graph or 0.9.0 path,
            // branch fallback, warnings, filters and what they left out.
            devctx_mcp::state::impact_at(
                &store,
                &project_root(&cfg)?,
                cfg.indexing.default_branch(),
                &symbol,
                depth,
                &q,
            )
            .map_err(|e| anyhow!(e))?
        }
    };
    print_impact_answer(&symbol, depth, &json);
    Ok(())
}

/// `devctx map` — the repo map (PLAN-009 TASK-011): the same text as the
/// `repo_map` tool, through the server when there is one.
fn cmd_map(q: devctx_mcp::repo_map::RepoMapQuery) -> Result<()> {
    // A bad parameter is refused before a server or a store is touched.
    q.validate().map_err(|e| anyhow!(e))?;
    let cfg = load_project()?;
    let text = match remote::ensure_cli(&cfg)? {
        Some(r) => r.repo_map(&q)?,
        None => {
            let store = open_store(&cfg, configured_dimension(&cfg))?;
            devctx_mcp::state::repo_map_at(
                &store,
                &project_root(&cfg)?,
                cfg.indexing.default_branch(),
                &q,
            )
            .map_err(|e| anyhow!(e))?
        }
    };
    print!("{text}");
    Ok(())
}

/// `devctx skeleton <file>` — the file's structure (PLAN-009 TASK-014): the
/// same text as the `skeleton` tool, through the server when there is one.
fn cmd_skeleton(file: String) -> Result<()> {
    // A bad parameter is refused before a server or a store is touched.
    devctx_mcp::skeleton::SkeletonQuery::of(file.clone())
        .validate()
        .map_err(|e| anyhow!(e))?;
    let cfg = load_project()?;
    let cwd = std::env::current_dir()?;
    let q = devctx_mcp::skeleton::SkeletonQuery::of(skeleton_file_arg(
        &cwd,
        &project_root(&cfg)?,
        &file,
    ));
    let text = match remote::ensure_cli(&cfg)? {
        Some(r) => r.skeleton(&q)?,
        None => {
            let store = open_store(&cfg, configured_dimension(&cfg))?;
            devctx_mcp::state::skeleton_at(
                &store,
                &project_root(&cfg)?,
                cfg.indexing.default_branch(),
                &q,
            )
            .map_err(|e| anyhow!(e))?
        }
    };
    print!("{text}");
    Ok(())
}

/// `file` as `devctx skeleton` sends it: a relative path is the shell's,
/// relative to `cwd`; when that lands inside `root` (lexically, `..`
/// resolved against `cwd`), it is sent relative to the root. Anything else
/// goes as typed and the tool decides.
fn skeleton_file_arg(cwd: &std::path::Path, root: &std::path::Path, file: &str) -> String {
    use std::path::{Component, Path, PathBuf};
    if Path::new(file).is_absolute() {
        return file.to_string();
    }
    let mut abs = PathBuf::new();
    for c in cwd.join(file).components() {
        match c {
            Component::ParentDir => {
                abs.pop();
            }
            Component::CurDir => {}
            other => abs.push(other),
        }
    }
    let roots = [Some(root.to_path_buf()), root.canonicalize().ok()];
    let cwds = [
        abs.clone(),
        cwd.canonicalize().map_or(abs.clone(), |c| {
            c.join(abs.strip_prefix(cwd).unwrap_or(&abs))
        }),
    ];
    for r in roots.iter().flatten() {
        for a in &cwds {
            if let Ok(rel) = a.strip_prefix(r) {
                let parts: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                if !parts.is_empty() {
                    return parts.join("/");
                }
            }
        }
    }
    file.to_string()
}

/// `devctx traverse` — walk the symbol graph from a symbol.
fn cmd_traverse(q: devctx_mcp::state::TraverseQuery, as_json: bool) -> Result<()> {
    // A bad parameter is refused before a server or a store is touched.
    q.options().map_err(|e| anyhow!(e))?;
    let cfg = load_project()?;
    let json: serde_json::Value = match remote::ensure_cli(&cfg)? {
        Some(r) => serde_json::from_str(&r.traverse(&q)?)?,
        None => {
            let store = open_store(&cfg, configured_dimension(&cfg))?;
            devctx_mcp::state::traverse_at(
                &store,
                &project_root(&cfg)?,
                cfg.indexing.default_branch(),
                &q,
            )
            .map_err(|e| anyhow!(e))?
        }
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&json)?);
    } else {
        print_traverse_answer(&json);
    }
    Ok(())
}

/// Human output of a `traverse` answer: the root (or the candidates), each
/// node by depth with the relation that reached it, and the notes on stderr.
fn print_traverse_answer(json: &serde_json::Value) {
    if let Some(why) = json["branch_fallback"]["why"].as_str() {
        eprintln!("· branch_fallback: {why}");
    }
    let root = &json["root"];
    println!(
        "Traverse from `{}`{}:",
        root["symbol"].as_str().unwrap_or(""),
        root["file"]
            .as_str()
            .map(|f| format!(" ({f}:{})", root["line"]))
            .unwrap_or_default()
    );
    if let Some(c) = json["candidates"].as_array() {
        println!("  {} definitions (pass --sym to start from one):", c.len());
        for c in c {
            println!(
                "    {} {} — {}:{}",
                c["sym"].as_str().unwrap_or(""),
                c["symbol"].as_str().unwrap_or(""),
                c["file"].as_str().unwrap_or(""),
                c["line"]
            );
        }
    }
    let nodes = json["nodes"].as_array().cloned().unwrap_or_default();
    if nodes.is_empty() {
        println!("  (none)");
    }
    for n in &nodes {
        let mut line = format!(
            "  [{}] {} ({}, {}, {})",
            n["depth"],
            n["symbol"].as_str().unwrap_or(""),
            n["kind"].as_str().unwrap_or("?"),
            n["via"].as_str().unwrap_or(""),
            n["confidence"].as_str().unwrap_or("")
        );
        for mark in ["test", "external", "undecided"] {
            if n[mark].as_bool() == Some(true) {
                line.push_str(&format!(" [{mark}]"));
            }
        }
        if let (Some(f), Some(l)) = (n["file"].as_str(), n["line"].as_i64()) {
            line.push_str(&format!(" — {f}:{l}"));
        }
        println!("{line}");
    }
    if let Some(note) = traverse_page_note(json) {
        eprintln!("{note}");
    }
    if let Some(d) = json["partial"]["from_depth"].as_u64() {
        eprintln!("· depth {d} and below were not read: the page was already full");
    }
    if let Some(n) = json["below_confidence"]["count"].as_u64() {
        eprintln!("· {n} symbol(s) below the confidence shown (--min-confidence low lists them)");
    }
    let (tests, external) = (
        json["excluded"]["tests"].as_u64().unwrap_or(0),
        json["excluded"]["external"].as_u64().unwrap_or(0),
    );
    if tests + external > 0 {
        eprintln!(
            "· left out: {tests} test symbol(s), {external} external destination(s) \
             (--include-tests / --include-external list them)"
        );
    }
    if let Some(r) = json["dispatch"]["reason"].as_str() {
        eprintln!("· dispatch was not followed ({r})");
    }
    if let Some(n) = json["omitted_for_budget"]["count"].as_u64() {
        eprintln!("· {n} node(s) did not fit the output budget");
    }
}

/// The paging line of a `traverse` answer, when there is a next page: with
/// `partial` the total is a floor (`>= N`, review of TASK-013, MINOR 3).
fn traverse_page_note(json: &serde_json::Value) -> Option<String> {
    let next = json["next_offset"].as_u64()?;
    let total = json["total"].as_u64().unwrap_or(0);
    let at_least = if json["total_is_lower_bound"].as_bool() == Some(true) {
        ">= "
    } else {
        ""
    };
    Some(format!(
        "· {at_least}{total} node(s) in all; --offset {next} shows the next page"
    ))
}

/// Human output of an `impact_analysis` answer: notes on stderr, the two
/// directions on stdout, each symbol with its confidence and marks.
fn print_impact_answer(symbol: &str, depth: usize, json: &serde_json::Value) {
    let note = |k: &str, sub: &str| {
        json.get(k)
            .and_then(|v| v.get(sub))
            .and_then(|w| w.as_str())
            .map(str::to_string)
    };
    if let Some(why) = note("branch_fallback", "why") {
        eprintln!("· branch_fallback: {why}");
    }
    if let Some(w) = json.get("warning").and_then(|w| w.as_str()) {
        eprintln!("· warning: {w}");
    }
    println!("Impact of `{symbol}` (depth {depth}):");
    let merged: Vec<String> = json["resolved_symbols"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    print_expansion(symbol, &merged);
    print_impact("callers (upstream)", &json["upstream"]);
    print_impact("callees (downstream)", &json["downstream"]);
    let count = |k: &str, sub: &str| {
        json.get(k)
            .and_then(|v| v.get(sub))
            .and_then(|c| c.as_u64())
    };
    if let Some(n) = count("below_confidence", "count") {
        eprintln!("· {n} symbol(s) below the confidence shown (--min-confidence low lists them)");
    }
    if let Some(n) = count("undecided_calls", "count") {
        eprintln!(
            "· {n} call(s) to the name the index could not decide, outside tests and listed \
             callers (--min-confidence low lists their callers)"
        );
    }
    let (tests, external) = (
        count("excluded", "tests").unwrap_or(0),
        count("excluded", "external").unwrap_or(0),
    );
    if tests + external > 0 {
        eprintln!(
            "· left out: {tests} test symbol(s), {external} external callee(s) \
             (--include-tests / --include-external list them)"
        );
    }
    if let Some(n) = count("omitted_by_limit", "count") {
        eprintln!("· {n} symbol(s) past --max-nodes were counted, not listed or walked");
    }
    if let Some(n) = count("omitted_for_budget", "count") {
        eprintln!("· {n} symbol(s) did not fit the output budget");
    }
}

/// Root to read `plans/` from (PLAN-007 DD-2): inside a DevCtxEngine project, its own root — or,
/// when it declares `group:` and has no `plans/` of its own, the workspace above it that does —
/// else the cwd itself. Plans exist in git whether or not the repo is indexed, and the hook that
/// calls this needs an answer even in a fresh clone.
fn plan_status_root() -> Result<devctx_core::plans::PlansRoot> {
    let cwd = std::env::current_dir().context("resolving current directory")?;
    let home = devctx_mcp::state::home_dir();
    if let Some(cfg_path) = find_config_file(&cwd) {
        let cfg = ProjectConfig::load(&cfg_path)?;
        let root = project_root(&cfg)?;
        let group_declared = !cfg.project.group.trim().is_empty();
        return Ok(devctx_core::plans::resolve_plans_root(
            Some(&root),
            None,
            group_declared,
            home.as_deref(),
        ));
    }
    Ok(devctx_core::plans::resolve_plans_root(
        None,
        Some(&cwd),
        false,
        home.as_deref(),
    ))
}

/// `devctx plan-status [PLAN] [--format json]`: reads `plans/` straight off disk — no store, no
/// daemon (`remote::ensure` is deliberately never called here) — so the SessionStart hook can
/// call it on every turn without cost.
fn cmd_plan_status(plan: Option<String>, format: OutputFormat) -> Result<()> {
    let root = plan_status_root()?;
    let value =
        devctx_mcp::state::plan_status_value_in(&root, plan.as_deref()).map_err(|e| anyhow!(e))?;

    if matches!(format, OutputFormat::Json) {
        println!("{}", serde_json::to_string(&value)?);
        return Ok(());
    }

    if let Some(plan_id) = value.get("plan").and_then(|v| v.as_str()) {
        let title = truncate_chars(value["title"].as_str().unwrap_or(""), 60);
        let done = value["done"].as_u64().unwrap_or(0);
        let total = value["total"].as_u64().unwrap_or(0);
        let skipped = format_skipped(value["skipped"].as_u64().unwrap_or(0));
        let list = devctx_mcp::state::plan_status_value_in(&root, None).map_err(|e| anyhow!(e))?;
        let active = list["active"].as_str() == Some(plan_id);
        let marker = if active { " (activo)" } else { "" };
        println!("{plan_id} {title} — {done}/{total} done{skipped}{marker}");
        print_plan_status_block(&value, "  ");
        return Ok(());
    }

    let plans = value["plans"].as_array().cloned().unwrap_or_default();
    if plans.is_empty() {
        println!("sin planes");
        return Ok(());
    }
    let active = value["active"].as_str().map(str::to_string);
    for p in &plans {
        let id = p["id"].as_str().unwrap_or("");
        let done = p["done"].as_u64().unwrap_or(0);
        let total = p["total"].as_u64().unwrap_or(0);
        let skipped = format_skipped(p["skipped"].as_u64().unwrap_or(0));
        let title = truncate_chars(p["title"].as_str().unwrap_or(""), 40);
        let marker = if active.as_deref() == Some(id) {
            " *"
        } else {
            ""
        };
        println!("{id}  {done}/{total}{skipped}  {title}{marker}");
    }
    if let Some(active_id) = active {
        let detail = devctx_mcp::state::plan_status_value_in(&root, Some(&active_id))
            .map_err(|e| anyhow!(e))?;
        println!();
        print_plan_status_block(&detail, "  ");
    }
    Ok(())
}

/// ` (+N skipped)` for the progress columns, empty when nothing was skipped: a plan whose
/// remaining tasks were dropped on purpose must not read as unfinished. `done` stays the
/// JSON's `done`, so the numbers still match `--format json`.
fn format_skipped(skipped: u64) -> String {
    if skipped == 0 {
        String::new()
    } else {
        format!(" (+{skipped} skipped)")
    }
}

/// Renders the `listas` / `en curso` / `bloqueadas` / warning lines of a plan-status detail JSON.
fn print_plan_status_block(value: &serde_json::Value, indent: &str) {
    let empty = Vec::new();
    let ready = value["ready"].as_array().unwrap_or(&empty);
    let in_progress = value["in_progress"].as_array().unwrap_or(&empty);
    let blocked = value["blocked"].as_array().unwrap_or(&empty);
    println!("{indent}listas:     {}", format_task_list(ready));
    println!("{indent}en curso:   {}", format_task_list(in_progress));
    println!("{indent}bloqueadas: {}", format_blocked_list(blocked));
    let warn_count = value["warnings"].as_array().map(Vec::len).unwrap_or(0);
    if warn_count > 0 {
        let plural = if warn_count == 1 { "" } else { "s" };
        println!("{indent}⚠ {warn_count} warning{plural}");
    }
}

fn format_task_list(items: &[serde_json::Value]) -> String {
    if items.is_empty() {
        return "—".to_string();
    }
    items
        .iter()
        .map(|it| {
            format!(
                "{} {}",
                it["id"].as_str().unwrap_or(""),
                truncate_chars(it["title"].as_str().unwrap_or(""), 28)
            )
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Truncates `s` to at most `max_chars` characters (not bytes — titles carry accents and em
/// dashes), appending `…` when it cuts. Keeps the compact `table` format inside the hook's
/// output budget without an arbitrary byte cut landing mid-character.
fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn format_blocked_list(items: &[serde_json::Value]) -> String {
    if items.is_empty() {
        return "0".to_string();
    }
    let parts: Vec<String> = items
        .iter()
        .map(|it| {
            let id = it["id"].as_str().unwrap_or("");
            let waiting: Vec<&str> = it["waiting_on"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            format!("{id} espera {}", waiting.join(", "))
        })
        .collect();
    format!("{} ({})", items.len(), parts.join("; "))
}

/// Say out loud when a bare name stood for more than one declaration.
///
/// The radius printed underneath is the union of all of them. Left unsaid, it
/// reads as one method reaching unusually far — which is a different claim, and
/// the kind of wrong that gets acted on.
fn print_expansion(symbol: &str, merged: &[String]) {
    match merged {
        [] => {}
        [only] => println!("  `{symbol}` is `{only}`."),
        names => {
            println!(
                "  `{symbol}` names {} declarations, merged below:",
                names.len()
            );
            for n in names {
                println!("    {n}");
            }
        }
    }
}

/// Extract `[{symbol, depth}]` from a server JSON array into `(symbol, depth)`.
fn print_impact(label: &str, items: &serde_json::Value) {
    println!("  {label}:");
    let items = items.as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        println!("    (none)");
        return;
    }
    // The answer is already by depth (and within a depth by confidence,
    // rank and name); a stable sort keeps that order.
    let mut sorted = items;
    sorted.sort_by_key(|e| e["depth"].as_u64().unwrap_or(0));
    for e in &sorted {
        let mut line = format!(
            "    {} (depth {}",
            e["symbol"].as_str().unwrap_or(""),
            e["depth"].as_u64().unwrap_or(0)
        );
        if let Some(c) = e.get("confidence").and_then(|c| c.as_str()) {
            line.push_str(&format!(", {c}"));
        }
        line.push(')');
        for mark in ["test", "external", "undecided"] {
            if e.get(mark).and_then(|m| m.as_bool()) == Some(true) {
                line.push_str(&format!(" [{mark}]"));
            }
        }
        if let (Some(f), Some(l)) = (e.get("file").and_then(|f| f.as_str()), e.get("line")) {
            line.push_str(&format!(" — {f}:{l}"));
        }
        println!("{line}");
    }
}

/// `devctx summarize` — summarize a file.
fn cmd_summarize(path: PathBuf, query: Option<String>, tokens: Option<usize>) -> Result<()> {
    let cfg = load_project()?;
    let content =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    if let Some(r) = remote::ensure_cli(&cfg)? {
        println!(
            "{}",
            r.summarize(&content, query.as_deref(), tokens.unwrap_or(200))?
        );
        return Ok(());
    }
    let target = tokens.unwrap_or(cfg.summarization.target_tokens);

    // The extractive summarizer needs an embedder; other providers don't.
    let extractive =
        cfg.summarization.provider.is_empty() || cfg.summarization.provider == "extractive";
    let embedder: Option<Arc<dyn EmbeddingProvider>> = if extractive {
        Some(Arc::from(build_embedder(&cfg)?))
    } else {
        None
    };

    let summarizer = create_summarizer(
        &SummarizeSettings {
            provider: cfg.summarization.provider.clone(),
            require_local: cfg.summarization.require_local,
            target_tokens: target,
            model: cfg.summarization.model.clone(),
            api_key: None,
        },
        embedder,
    )?;
    println!(
        "{}",
        summarizer.summarize(&content, query.as_deref(), target)?
    );
    Ok(())
}

/// `devctx routes` — list framework-aware HTTP routes.
fn cmd_routes(method: Option<String>, path: Option<String>) -> Result<()> {
    let cfg = load_project()?;
    if let Some(r) = remote::ensure_cli(&cfg)? {
        let raw = r.routes(method.as_deref(), path.as_deref())?;
        let value: serde_json::Value = serde_json::from_str(&raw)?;
        // The object of the output contract, or the bare array of a server
        // older than 0.9.
        let answer = devctx_core::search_hits(&value);
        if let Some(f) = &answer.branch_fallback {
            let why = f.get("why").and_then(|w| w.as_str()).unwrap_or_default();
            eprintln!("· branch_fallback: {why}");
        }
        if let Some(w) = answer.warning.as_ref().and_then(|w| w.as_str()) {
            eprintln!("· warning: {w}");
        }
        if let Some(line) = omitted_line(answer.omitted.as_ref()) {
            eprintln!("· {line}");
        }
        if answer.hits.is_empty() {
            println!("No routes.");
            return Ok(());
        }
        for h in &answer.hits {
            let s = |k| h.get(k).and_then(|v| v.as_str()).unwrap_or("");
            let handler = if s("handler").is_empty() {
                "-"
            } else {
                s("handler")
            };
            println!(
                "{:6} {}  [{}] {} ({}:{})",
                s("method"),
                s("path"),
                s("framework"),
                handler,
                s("file"),
                h.get("line").and_then(|v| v.as_i64()).unwrap_or(0)
            );
        }
        return Ok(());
    }
    let store = open_store(&cfg, configured_dimension(&cfg))?;
    let (repo, branch, fallback, stale) = devctx_mcp::state::graph_target(
        &store,
        &project_root(&cfg)?,
        cfg.indexing.default_branch(),
    )
    .map_err(|e| anyhow!(e))?;
    let routes = store.search_routes(&repo, &branch, method.as_deref(), path.as_deref())?;
    if let Some(f) = &fallback {
        let why = f.get("why").and_then(|w| w.as_str()).unwrap_or_default();
        eprintln!("· branch_fallback: {why}");
    }
    if stale {
        eprintln!("· warning: {}", devctx_mcp::state::STALE_EXTRACTOR_WARNING);
    }
    if routes.is_empty() {
        println!("No routes.");
        return Ok(());
    }
    for r in &routes {
        let handler = if r.handler_symbol.is_empty() {
            "-"
        } else {
            &r.handler_symbol
        };
        println!(
            "{:6} {}  [{}] {} ({}:{})",
            r.http_method, r.path, r.framework, handler, r.file, r.line
        );
    }
    Ok(())
}

/// A CLI progress bar for indexing (shows elapsed time, ETA and the current file).
struct IndexBar {
    bar: indicatif::ProgressBar,
}

impl IndexBar {
    fn new() -> Self {
        let bar = indicatif::ProgressBar::new(0);
        bar.set_style(
            indicatif::ProgressStyle::with_template(
                "  {spinner:.green} [{elapsed_precise}] [{bar:32.cyan/blue}] {pos}/{len} \
                 (eta {eta}) {msg}",
            )
            .unwrap()
            .progress_chars("=> "),
        );
        Self { bar }
    }

    fn finish(&self) {
        self.bar.finish_and_clear();
    }
}

impl IndexBar {
    /// Place the bar at an absolute position, for a run being *observed*
    /// rather than driven.
    ///
    /// [`ProgressSink::file`] advances by one because the local path calls it
    /// once per file. A poller instead receives the server's running total, and
    /// incrementing on each poll would count the same file once per tick.
    ///
    /// The length is re-applied on every poll, not just when the bar is built:
    /// a total read once and kept is a total that goes stale the moment the
    /// server starts reporting a different run, and the position then walks
    /// straight past it.
    fn set(&self, done: usize, total: usize, file: &str) {
        self.bar.set_length(total as u64);
        self.bar.set_position(done as u64);
        self.bar.set_message(file.to_string());
    }
}

impl ProgressSink for IndexBar {
    fn start(&self, total: usize) {
        self.bar.set_length(total as u64);
    }
    fn file(&self, path: &str) {
        self.bar.set_message(path.to_string());
        self.bar.inc(1);
    }
}

/// Resolve a scope name to the project key its memories are stored under, and
/// whether that key lives in the central store rather than this project's.
fn scope_key(cfg: &ProjectConfig, scope: &str) -> Result<(String, bool)> {
    match scope {
        "local" => Ok((project_name(cfg), false)),
        "global" => Ok((devctx_memory::GLOBAL_PROJECT.to_string(), true)),
        "group" => {
            if cfg.project.group.is_empty() {
                bail!(
                    "this project declares no group; set `project.group` in its config, \
                     or use --scope local or --scope global"
                );
            }
            Ok((devctx_memory::group_project(&cfg.project.group), true))
        }
        other => bail!("unknown scope `{other}`; expected local, group or global"),
    }
}

/// Open whichever store holds `key`.
///
/// The daemon must be stopped either way: DuckDB allows one writing process,
/// and these commands are rare enough that saying so is better than routing
/// bulk reads and writes through HTTP.
fn store_for_key(cfg: &ProjectConfig, central: bool) -> Result<Store> {
    if central {
        Ok(Central::open()
            .context(
                "opening the central store (stop a running daemon first: \
                 `devctx serve --central --stop`)",
            )?
            .store()
            .try_clone()?)
    } else {
        open_store(cfg, configured_dimension(cfg))
            .context("opening the store (stop a running server first: `devctx serve --stop`)")
    }
}

/// `devctx memories export` — write a scope's memories to stdout as JSONL.
fn cmd_memories_export(scope: &str, repo: Option<&str>) -> Result<()> {
    let cfg = load_project()?;
    let (key, central) = scope_key(&cfg, scope)?;
    let store = store_for_key(&cfg, central)?;

    let model = cfg.embeddings.model.clone();
    let dim = configured_dimension(&cfg);
    let mut written = 0usize;
    for m in store.all_memories(&key)? {
        if let Some(r) = repo {
            if m.repo != r {
                continue;
            }
        }
        let embedding = store
            .vector_by_id(&m.id)?
            .map(|vector| transfer::Embedding {
                model: model.clone(),
                dim,
                vector,
            });
        println!("{}", transfer::to_line(&m, embedding)?);
        written += 1;
    }
    // stderr, so it does not land in the file being redirected.
    eprintln!("Exported {written} memories from `{key}`.");
    Ok(())
}

/// `devctx memories import` — add memories from a JSONL file.
fn cmd_memories_import(file: &std::path::Path, scope: Option<&str>, dry_run: bool) -> Result<()> {
    let cfg = load_project()?;
    // A compaction's sidecar (PLAN-009 TASK-018): a DuckDB file, not JSONL.
    if file.extension().is_some_and(|e| e == "duckdb") {
        return restore_memories_from_sidecar(&cfg, file, dry_run);
    }
    let raw =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;

    let mut lines: Vec<transfer::TransferLine> = Vec::new();
    for (n, l) in raw.lines().enumerate() {
        if l.trim().is_empty() {
            continue;
        }
        lines
            .push(transfer::from_line(l).with_context(|| format!("{}:{}", file.display(), n + 1))?);
    }

    // Grouped by destination first: a file may carry memories of several
    // scopes, and each destination is a different store.
    let mut by_key: std::collections::BTreeMap<String, Vec<transfer::TransferLine>> =
        Default::default();
    for line in lines {
        let key = match scope {
            Some(s) => scope_key(&cfg, s)?.0,
            None => line.memory.project.clone(),
        };
        by_key.entry(key).or_default().push(line);
    }

    let model = cfg.embeddings.model.clone();
    let dim = configured_dimension(&cfg);
    for (key, incoming) in by_key {
        let central = key.starts_with('@');

        // When the shared tiers are backed by Supabase, a central key cannot be
        // written through a raw DuckDB `Store`: route it through `Central`, which
        // re-embeds with the pinned API model and upserts into the hosted store.
        // This is the migration path from a local `central.duckdb` into Supabase.
        let supabase = central
            && devctx_central::CentralPaths::resolve()
                .ok()
                .and_then(|p| devctx_central::CentralConfig::load_or_default(&p.config).ok())
                .map(|c| c.shared.is_supabase())
                .unwrap_or(false);
        if supabase {
            let c = Central::open().context("opening the Supabase-backed central store")?;
            let (scope, group) = match key.strip_prefix("@group:") {
                Some(g) => ("group".to_string(), g.to_string()),
                None => ("global".to_string(), String::new()),
            };
            let (mut added, mut skipped) = (0usize, 0usize);
            for line in incoming {
                if dry_run {
                    added += 1;
                    continue;
                }
                let m = &line.memory;
                let res = c.remember(&devctx_memory::RememberRequest {
                    title: m.title.clone(),
                    content: m.content.clone(),
                    memory_type: m.memory_type.clone(),
                    topic_key: m.topic_key.clone(),
                    tags: m.tags.clone(),
                    scope: scope.clone(),
                    group: group.clone(),
                    author: m.author.clone(),
                    repo: m.repo.clone(),
                    branch: m.branch.clone(),
                    files: m.files.clone(),
                    now: devctx_central::now_stamp(),
                    ..Default::default()
                })?;
                match res.status {
                    devctx_memory::RememberStatus::Duplicate => skipped += 1,
                    _ => added += 1,
                }
            }
            let verb = if dry_run { "would import" } else { "imported" };
            println!("{verb} {added} memories into `{key}` (supabase) · {skipped} already present");
            continue;
        }

        let store = store_for_key(&cfg, central)?;
        let mut existing = store.all_memories(&key)?;
        let mut report = transfer_apply::ImportReport::default();
        let (mut reused, mut recomputed) = (0usize, 0usize);
        let mut embedder = None;

        for line in incoming {
            let outcome = transfer_apply::decide(&line.memory, &existing);
            report.record(&line.memory, outcome);
            if outcome == transfer_apply::Outcome::AlreadyPresent || dry_run {
                continue;
            }
            let mut m = transfer_apply::prepare(&line.memory, outcome);
            m.project = key.clone();
            m.vector_id = m.id.clone();

            // Reuse the embedding only on an exact match. The same model name
            // across two implementations produced vectors 0.76-0.87 apart from
            // each other's — close enough to look right, wrong enough to rank
            // everything incorrectly.
            let vector = match &line.embedding {
                Some(e) if e.model == model && e.dim == dim => {
                    reused += 1;
                    e.vector.clone()
                }
                _ => {
                    recomputed += 1;
                    if embedder.is_none() {
                        embedder = Some(build_embedder(&cfg)?);
                    }
                    let e = embedder.as_ref().expect("just built");
                    e.embed(&[m.content.clone()])?.remove(0)
                }
            };

            store.upsert_memory(&m)?;
            store.upsert(&[devctx_core::VectorPoint {
                id: m.id.clone(),
                vector,
                text: m.content.clone(),
                metadata: devctx_core::VectorMetadata {
                    repo: m.repo.clone(),
                    branch: m.branch.clone(),
                    symbol: m.title.clone(),
                    symbol_type: m.memory_type.clone(),
                    language: "memory".to_string(),
                    chunk_level: "memory".to_string(),
                    memory_type: m.memory_type.clone(),
                    memory_scope: m.scope.clone(),
                    memory_tags: m.tags.clone(),
                    ..Default::default()
                },
            }])?;
            existing.push(m);
        }

        let verb = if dry_run { "would import" } else { "imported" };
        println!(
            "{verb} {} memories into `{key}` · {} already present",
            report.added, report.already
        );
        if reused > 0 || recomputed > 0 {
            println!("  embeddings: {reused} reused ({model}/{dim}), {recomputed} recomputed");
        }
        if !report.collisions.is_empty() {
            println!(
                "  {} topic collisions kept separately:",
                report.collisions.len()
            );
            for t in &report.collisions {
                println!("    · {t}");
            }
        }
    }
    Ok(())
}

/// `devctx memories import <index>.pre-compact.duckdb`: put back the memories
/// a compaction saved that the index lacks, embedding each again (the
/// sidecar has no vectors). Only ever adds.
fn restore_memories_from_sidecar(
    cfg: &ProjectConfig,
    side: &std::path::Path,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        bail!("--dry-run is for JSONL files; a sidecar restore only ever adds, run it without");
    }
    let store = open_store(cfg, configured_dimension(cfg))
        .context("opening the store (stop a running server first: `devctx serve --stop`)")?;
    // The embedder first, and its width against the index's: a restore whose
    // embedding cannot work must not start writing rows (review D2). A run
    // cut anyway is finished by the next one, which embeds every restored
    // memory still without a vector.
    let embedder = build_embedder(cfg)?;
    if let Some(stored) = store.stored_dimension()? {
        if stored != embedder.dimension() {
            bail!(
                "the index stores vectors of width {stored} and the configured model makes {}; \
                 nothing was restored",
                embedder.dimension()
            );
        }
    }
    let report = devctx_store::compact::restore_from_sidecar(&store, side, &mut |m| {
        devctx_memory::index_memory_vectors(&store, embedder.as_ref(), m)
            .map_err(|e| devctx_store::StoreError::Decode(e.to_string()))
    })?;
    println!(
        "restored {} memories from {} · {} already present · {} embedded · {} symbol \
         references · {} sessions",
        report.added,
        side.display(),
        report.already,
        report.embedded,
        report.refs,
        report.sessions
    );
    Ok(())
}

/// `devctx memory-forget` — remove a single memory, wherever it lives.
///
/// Looks in this project's store and then the central one, because the caller
/// has an id from a `recall` that already blended the tiers and has no reason
/// to know which of them answered.
fn cmd_memory_forget(id: String) -> Result<()> {
    let cfg = load_project()?;
    // A locked project store is not a reason to give up: the memory is as
    // likely to be in the central one, and refusing because an unrelated
    // server holds this project's file would make deleting a shared memory
    // depend on stopping something that has nothing to do with it.
    match open_store(&cfg, configured_dimension(&cfg)) {
        Ok(store) => {
            if store.forget_memory(&id)? {
                println!("Forgot {id} (project `{}`).", cfg.project.name);
                return Ok(());
            }
        }
        Err(e) => eprintln!(
            "note: could not open this project's store ({e}); looking in the central one. \
             Stop its server with `devctx serve --stop` if the memory is a local one."
        ),
    }
    let central = Central::open().context(
        "opening the central store (if a central daemon is running, stop it first: \
         `devctx serve --central --stop`)",
    )?;
    if central.store().forget_memory(&id)? {
        println!("Forgot {id} (central store).");
        return Ok(());
    }
    bail!("no memory with id `{id}` in this project or the central store");
}

/// `devctx memory-purge` — drop memories that were written under a key this
/// store has no business holding, and the vectors that came with them.
///
/// Goes straight at the database rather than through a running server: this is
/// destructive and rare, and having to stop the server first is a feature.
fn cmd_memory_purge(project: String, dry_run: bool) -> Result<()> {
    let cfg = load_project()?;
    let store = open_store(&cfg, configured_dimension(&cfg)).context(
        "opening the store (if a `devctx serve` is running, stop it first: `devctx serve --stop`)",
    )?;
    let n = store.count_memories_for_project(&project)?;
    if n == 0 {
        println!(
            "No memories stored under `{project}` in {}.",
            cfg.project.name
        );
        return Ok(());
    }
    if dry_run {
        println!(
            "{n} memories under `{project}` would be deleted from {} (dry run).",
            cfg.project.name
        );
        return Ok(());
    }
    let removed = store.purge_memories_for_project(&project)?;
    println!(
        "Deleted {removed} memories under `{project}` from {}, with their vectors.",
        cfg.project.name
    );
    Ok(())
}

/// `devctx memory-stats` — show memory counts for the project.
fn cmd_memory_stats() -> Result<()> {
    let cfg = load_project()?;
    if let Some(r) = remote::ensure_cli(&cfg)? {
        println!("{}", r.memory_stats()?);
        return Ok(());
    }
    let store = open_store(&cfg, configured_dimension(&cfg))?;
    let stats = memory_stats(&store, &project_name(&cfg))?;
    println!("{} memories in {}", stats.total, cfg.project.name);
    for (ty, n) in &stats.by_type {
        println!("  {ty}: {n}");
    }
    Ok(())
}

/// A memory row from an old DevAI SQLite database.
struct OldMemory {
    title: String,
    content: String,
    memory_type: String,
    scope: String,
    project: String,
    topic_key: String,
    tags: String,
    author: String,
    repo: String,
    branch: String,
    files: String,
    created_at: String,
}

/// `devctx migrate` — import memories from an old DevAI SQLite DB, re-embedding
/// them with the currently-configured model (so it works for Granite too).
/// Code vectors/graph are regenerated by `devctx index`, not migrated.
fn cmd_migrate(from: Option<PathBuf>, dry_run: bool, keep_project: bool) -> Result<()> {
    let cfg = load_project()?;
    let src = from
        .or_else(default_old_db)
        .context("no old DevAI SQLite DB found; pass --from <path>")?;
    if !src.exists() {
        bail!("SQLite DB not found: {}", src.display());
    }
    println!("Reading memories from {}", src.display());

    let conn = rusqlite::Connection::open_with_flags(
        &src,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("opening {}", src.display()))?;
    let mut stmt = conn.prepare(
        "SELECT title, content, memory_type, scope, project, COALESCE(topic_key,''), \
                tags, author, repo, branch, files, created_at \
         FROM memories WHERE deleted_at IS NULL OR deleted_at = '' ORDER BY id",
    )?;
    let mems: Vec<OldMemory> = stmt
        .query_map([], |r| {
            Ok(OldMemory {
                title: r.get(0)?,
                content: r.get(1)?,
                memory_type: r.get(2)?,
                scope: r.get(3)?,
                project: r.get(4)?,
                topic_key: r.get(5)?,
                tags: r.get(6)?,
                author: r.get(7)?,
                repo: r.get(8)?,
                branch: r.get(9)?,
                files: r.get(10)?,
                created_at: r.get(11)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    println!("Found {} memories.", mems.len());

    if dry_run {
        let target = project_name(&cfg);
        for m in &mems {
            let proj = if keep_project && !m.project.is_empty() {
                &m.project
            } else {
                &target
            };
            println!("  · [{}] {}  → project `{proj}`", m.memory_type, m.title);
        }
        println!("(dry run — nothing written)");
        return Ok(());
    }
    if mems.is_empty() {
        return Ok(());
    }

    // Direct import so the project field is set exactly as chosen. If a server
    // owns the DB, the open fails — the error tells the user to stop it.
    let embedder = build_embedder(&cfg)?;
    let store = open_store(&cfg, embedder.dimension()).context(
        "opening the store (if a `devctx serve` is running, stop it first: `devctx serve --stop`)",
    )?;

    // `--keep-project` preserves each memory's original project; otherwise they
    // are imported under the current project so they're immediately findable.
    let target_project = project_name(&cfg);
    let (mut created, mut dup) = (0usize, 0usize);
    let mut to_central = 0usize;

    // Old stores had two scopes and used the shared one by default, so nearly
    // every row claims to be shared with the whole world when it is really
    // shared with this product's repositories. When the project declares a
    // group, that is where those memories belong.
    let group = cfg.project.group.clone();
    let shared_scope = if group.is_empty() {
        devctx_memory::SCOPE_GLOBAL
    } else {
        devctx_memory::SCOPE_GROUP
    };

    // Opened directly rather than through the daemon client, whose `remember`
    // takes a flat argument list and would drop each memory's original author,
    // files and timestamp — the history this import exists to preserve.
    let central = if mems.iter().any(|m| devctx_memory::is_global(&m.scope)) {
        Some(Central::open().context(
            "opening the central store (if a central daemon is running, stop it first: \
             `devctx serve --central --stop`)",
        )?)
    } else {
        None
    };

    for m in &mems {
        let project = if keep_project && !m.project.is_empty() {
            m.project.clone()
        } else {
            target_project.clone()
        };
        let req = RememberRequest {
            title: m.title.clone(),
            content: m.content.clone(),
            memory_type: m.memory_type.clone(),
            project,
            topic_key: m.topic_key.clone(),
            tags: m.tags.clone(),
            scope: if devctx_memory::is_global(&m.scope) {
                shared_scope.to_string()
            } else {
                m.scope.clone()
            },
            group: group.clone(),
            author: m.author.clone(),
            // Old stores left `repo` empty on almost every row, which would
            // strand the imported globals: `recall --scope global --repo X`
            // filters on it. The originating project is the best attribution
            // available, so fall back to it rather than importing them blind.
            repo: if m.repo.is_empty() {
                m.project.clone()
            } else {
                m.repo.clone()
            },
            branch: m.branch.clone(),
            files: m.files.clone(),
            session_id: String::new(),
            now: m.created_at.clone(),
        };
        // A globally-scoped memory belongs to the central store, which is the
        // source of truth for it. Writing it to the project store instead left
        // it unreachable: `recall` looks for globals in the central store, and
        // the local path filters by project — which a global row never matches.
        let shared = devctx_memory::is_global(&req.scope) || devctx_memory::is_group(&req.scope);
        let status = if let (true, Some(c)) = (shared, central.as_ref()) {
            to_central += 1;
            c.remember(&req)?.status
        } else {
            remember(&store, embedder.as_ref(), &req)?.status
        };
        match status {
            devctx_memory::RememberStatus::Duplicate => dup += 1,
            _ => created += 1,
        }
    }
    if to_central > 0 {
        let tier = if group.is_empty() {
            "the global space".to_string()
        } else {
            format!("group `{group}`")
        };
        println!("{to_central} shared memories went to the central store, in {tier}.");
    }
    println!(
        "Imported {created} memories ({dup} duplicates skipped), embedded with `{}`.",
        cfg.embeddings.model
    );
    if keep_project {
        println!("Kept original project names; query them with the matching project.");
    }
    println!("For code search, run `devctx index` to (re)build the index in DuckDB.");
    Ok(())
}

/// Locate an old DevAI SQLite DB: this project's `.devai`, then the global one.
fn default_old_db() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(".devai/state/index.db"));
    }
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(home).join(".local/share/devai/state/index.db"));
    }
    candidates.into_iter().find(|p| p.exists())
}

/// `devctx init` — write a `.devctx/config.yaml` for the target repo.
fn cmd_init(
    path: Option<PathBuf>,
    name: Option<String>,
    group: Option<String>,
    model: Option<String>,
    state_dir: Option<String>,
    yes: bool,
    download: bool,
) -> Result<()> {
    let root = match path {
        Some(p) => p,
        None => std::env::current_dir().context("resolving current directory")?,
    };
    let root = std::fs::canonicalize(&root)
        .with_context(|| format!("resolving path {}", root.display()))?;

    let cfg_path = root.join(devctx_core::CONFIG_FILE_NAME);
    if cfg_path.exists() {
        println!("Already initialized: {}", cfg_path.display());
        return Ok(());
    }

    let name = name.unwrap_or_else(|| {
        root.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".to_string())
    });

    // Inherit the machine's defaults — the embedding model, its directory, the
    // reranker — rather than the built-in ones.
    //
    // `projects add --init` already did this and `init` did not, so the two
    // ways of registering a repository produced different projects. The
    // difference was invisible where it mattered most: a machine configured for
    // a 384-dimensional multilingual model would get a *different*
    // 384-dimensional English one here, and nothing errors, because the widths
    // agree. The repository simply indexes itself into another vector space
    // than every other repository on the machine.
    let mut defaults = central_defaults();
    // Flags decide outright; otherwise ask, when there is someone to ask. A
    // non-interactive run keeps the machine defaults silently, which is what a
    // script or an agent needs — and `--yes` is how to get that on a terminal.
    let answers = if yes {
        init_wizard::Answers {
            model: model.clone(),
            state_dir: state_dir.clone(),
            group: group.clone(),
            ..Default::default()
        }
    } else {
        let asked = init_wizard::ask(
            &root,
            &defaults.embeddings,
            &models_in_use(),
            &groups_in_use(),
            &registered_project_names(),
        )?;
        init_wizard::Answers {
            // A flag that was passed was meant; it wins over the answer.
            model: model.clone().or(asked.model),
            state_dir: state_dir.clone().or(asked.state_dir),
            group: group.clone().or(asked.group),
            ..asked
        }
    };

    // Copying takes everything but this repository's own identity: the name and
    // path are what make it a different project, and the group is a claim about
    // this repository that the source cannot make for it.
    let mut copied: Option<ProjectConfig> = None;
    if let Some(src) = &answers.copy_from {
        let root = devctx_mcp::state::resolve_project_root(src).map_err(|e| anyhow!(e))?;
        let cfg = ProjectConfig::load(&root.join(devctx_core::CONFIG_FILE_NAME))
            .with_context(|| format!("reading the configuration of `{src}`"))?;
        defaults.embeddings = cfg.embeddings.clone();
        defaults.reranking = cfg.reranking.clone();
        copied = Some(cfg);
    }
    // What the offline setting will be, known before any file is fetched: a
    // machine or an answer that says "never go online" must stop the download.
    let offline = answers.offline.unwrap_or(defaults.embeddings.offline);
    let will_fetch = {
        use std::io::IsTerminal as _;
        may_download(offline, yes, download, std::io::stdin().is_terminal())
    };
    if let Some(key) = &answers.model {
        defaults.embeddings = choose_model(key, &defaults.embeddings, will_fetch)?;
    }
    if let Some(o) = answers.offline {
        defaults.embeddings.offline = o;
    }
    if let Some(r) = &answers.reranking {
        defaults.reranking = r.clone();
    }

    // Whatever model ends up configured — picked, copied or inherited from the
    // machine's defaults — a user-defined ONNX one never goes into the config
    // with an empty `model_dir`: the first index would fail much later, on a
    // path that names nothing.
    let mut fetch_key: Option<String> = None;
    if defaults.embeddings.provider == "local" {
        let key = defaults.embeddings.model.clone();
        if let Some(spec) = devctx_embed::registry::find_local(&key) {
            match model_files(
                spec.builtin.is_some(),
                &defaults.embeddings.model_dir,
                models::local_dir(&key),
                will_fetch,
            ) {
                ModelFiles::Ready(dir) => defaults.embeddings.model_dir = dir,
                ModelFiles::Fetch => fetch_key = Some(key),
                ModelFiles::Missing => bail!(missing_files_message(&key)),
            }
        }
    }

    if !yes {
        println!(
            "\n{}",
            init_wizard::summary(&name, &answers, &defaults.embeddings.model)
        );
        if !init_wizard::confirm(answers.language.unwrap_or_default()) {
            println!(
                "{}",
                wizard_text::Text::new(answers.language.unwrap_or_default()).nothing_written()
            );
            return Ok(());
        }
    }

    // The files are fetched only now, once the person has confirmed (or there
    // was nobody to ask and `--download` said so): not before the summary.
    if let Some(key) = &fetch_key {
        let dir = models::download(key)?;
        defaults.embeddings.model_dir = dir.to_string_lossy().into_owned();
    }

    // Taken before `base` swallows the `None` case: a project that was NOT
    // copied from must fall through to the machine defaults, and
    // `unwrap_or_default()` would hand back a built-in that looks like a choice.
    let copied_language = copied.as_ref().map(|c| c.language);
    let copied_storage = copied.as_ref().map(|c| c.storage.clone());
    let base = copied.unwrap_or_default();
    let cfg = ProjectConfig {
        project: Project {
            name,
            path: root.to_string_lossy().into_owned(),
            group: answers.group.clone().unwrap_or_default(),
        },
        state_dir: answers.state_dir.clone().unwrap_or(base.state_dir),
        // What the user just said, then what a copied project carries, then the
        // machine's default, then the built-in. `language` and `storage` used to
        // skip the third step entirely: setting them under `defaults:` in the
        // central config changed nothing, and there was no sign that it had not.
        language: answers
            .language
            .or(copied_language)
            .or(defaults.language)
            .unwrap_or_default(),
        embeddings: defaults.embeddings,
        storage: answers
            .storage
            .clone()
            .or(copied_storage)
            .or(defaults.storage)
            .unwrap_or_default(),
        indexing: answers.indexing.clone().unwrap_or(base.indexing),
        search: base.search,
        reranking: defaults.reranking,
        summarization: answers.summarization.clone().unwrap_or(base.summarization),
    };

    devctx_central::write_project_config(&cfg_path, &cfg)
        .with_context(|| format!("writing {}", cfg_path.display()))?;
    if answers.model.is_some() {
        adopt_as_machine_default(&cfg.embeddings);
    }

    println!("Initialized DevCtxEngine project at {}", cfg_path.display());
    warn_if_not_a_repo(&root);
    register_centrally(&root);
    Ok(())
}

/// Draws an indexing run that is happening inside the server.
///
/// The local path drives [`IndexBar`] straight from the pipeline. A routed
/// index runs in another process, so there is nothing to drive it with: this
/// polls `/index/progress` and places the bar at whatever the server reports.
///
/// Until the server has diffed there is no total to draw, and a server built
/// before that endpoint existed never answers at all. Both cases fall back to
/// the spinner and elapsed seconds that came before — because a progress bar
/// must never be the reason an index fails or looks broken.
struct ServerProgress {
    done: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ServerProgress {
    /// How long to wait between polls. Fast enough to feel live against a run
    /// measured in minutes, slow enough to be free.
    const POLL: std::time::Duration = std::time::Duration::from_millis(200);
    /// Consecutive failures after which we stop asking and just spin. Three
    /// covers a request lost to a busy moment; a server without the endpoint
    /// fails every time and settles here.
    const GIVE_UP_AFTER: u32 = 3;

    fn start(remote: remote::Remote, label: &str) -> Self {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = done.clone();
        let label = label.to_string();
        let handle = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let frames = ['|', '/', '-', '\\'];
            let (mut tick, mut failures) = (0usize, 0u32);
            let mut bar: Option<IndexBar> = None;
            // Which run the bar on screen belongs to. A run that ends and one
            // that begins between two polls is invisible in the counts alone —
            // both are `running`, and the new one's `done` starts climbing
            // against whatever was drawn for the old one.
            let mut showing = 0u64;

            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                if failures < Self::GIVE_UP_AFTER {
                    match remote.index_progress() {
                        // `running` matters as much as the count: when a run
                        // ends its final totals stay behind for whoever polls
                        // last, so a second index would otherwise draw the
                        // previous run's finished bar until this one resets it.
                        Ok(p) if p.running && p.total > 0 => {
                            failures = 0;
                            // A new run gets a new bar rather than a rescaled
                            // one: the elapsed time and ETA belong to the run
                            // being measured, and carrying them over would date
                            // this run from the start of the previous one.
                            if p.run != showing {
                                if let Some(b) = bar.take() {
                                    b.finish();
                                }
                                showing = p.run;
                            }
                            let b = bar.get_or_insert_with(IndexBar::new);
                            b.set(p.done, p.total, &p.file);
                        }
                        // Reachable but not counting yet: still diffing.
                        Ok(_) => failures = 0,
                        Err(_) => failures += 1,
                    }
                }
                if bar.is_none() {
                    eprint!(
                        "\r{} {label}… {}s ",
                        frames[tick % frames.len()],
                        start.elapsed().as_secs()
                    );
                    let _ = std::io::Write::flush(&mut std::io::stderr());
                }
                tick += 1;
                std::thread::sleep(Self::POLL);
            }

            match bar {
                Some(b) => b.finish(),
                None => {
                    eprint!("\r{}\r", " ".repeat(label.len() + 24));
                    let _ = std::io::Write::flush(&mut std::io::stderr());
                }
            }
        });
        Self {
            done,
            handle: Some(handle),
        }
    }

    fn stop(mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Whether `path` sits inside a git work tree.
///
/// Indexing is built on `git diff`, so a directory outside one can be
/// registered and configured but never indexed. Saying so at the moment of
/// registering costs nothing and saves a confusing failure later.
fn is_git_repo(path: &std::path::Path) -> bool {
    devctx_core::clean_git_env(&mut std::process::Command::new("git"))
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn warn_if_not_a_repo(path: &std::path::Path) {
    if !is_git_repo(path) {
        warn_not_a_repo(&path.display().to_string());
    }
}

fn warn_not_a_repo(path: &str) {
    eprintln!(
        "· {path} is not a git repository, so it cannot be indexed yet.\n  \
         Run `git init` there (and commit something), then `devctx index`."
    );
}

/// Add a freshly initialized repo to the central registry so it is discoverable
/// from other projects.
///
/// Best-effort on purpose: a central store that cannot be opened (unwritable
/// home, or a daemon holding the file) must not make `devctx init` fail — the
/// project config, which is what actually matters here, is already written.
fn register_centrally(root: &std::path::Path) {
    // Route through the daemon exactly as `projects add` does. Opening the
    // central store directly would take a second lock on a file another project
    // may already hold — which is the whole reason the daemon exists, and which
    // `init` was quietly bypassing.
    let name = match CentralPaths::resolve() {
        Ok(paths) => match devctx_central::client::ensure(&paths) {
            Some(r) => r
                .add(root, None, "", "", false)
                .map(|v| field(&v, "name"))
                .map_err(|e| e.to_string()),
            None => Central::open()
                .and_then(|c| {
                    c.register(&RegisterRequest {
                        root: root.to_path_buf(),
                        now: devctx_central::now_stamp(),
                        ..Default::default()
                    })
                })
                .map(|rec| rec.name)
                .map_err(|e| e.to_string()),
        },
        Err(e) => Err(e.to_string()),
    };
    match name {
        Ok(name) => println!("Registered in the central store as `{name}`"),
        Err(e) => eprintln!("· not registered centrally ({e}); run `devctx projects add` later"),
    }
}

/// `devctx status` — discover and summarize the active project config.
fn cmd_status() -> Result<()> {
    note_update();
    let cwd = std::env::current_dir().context("resolving current directory")?;
    let Some(cfg_path) = find_config_file(&cwd) else {
        println!("No DevCtxEngine project found (run `devctx init` first).");
        return Ok(());
    };
    let cfg = ProjectConfig::load(&cfg_path)?;
    if let Some(r) = remote::ensure_cli(&cfg)? {
        println!("DevCtxEngine {} (server mode)", devctx_core::VERSION);
        println!("  config:   {}", cfg_path.display());
        println!("{}", r.status()?);
        return Ok(());
    }

    println!("DevCtxEngine {}", devctx_core::VERSION);
    println!("  config:   {}", cfg_path.display());
    println!("  project:  {}", cfg.project.name);
    println!("  language: {:?}", cfg.language);
    println!(
        "  model:    {} ({})",
        cfg.embeddings.model, cfg.embeddings.provider
    );
    println!("  database: {}", cfg.db_path().display());
    Ok(())
}

/// Turn a lost connection into the truth about it, by asking the server.
///
/// The client losing its answer is not the server losing its work, and this
/// reported them as the same thing:
///
/// ```text
/// Error: http://127.0.0.1:55409/index: timed out reading response
/// ```
///
/// That arrived four seconds into a run that then indexed for two and a half
/// hours. Read as a failure it invites the two worst next moves — start the run
/// again on top of the one already going, or kill the process. I nearly did the
/// second one to a live index of fifteen hundred files.
///
/// So before reporting a failure, ask: `/index/progress` says whether a run is
/// still in flight and how far it has got. If one is, that is the message.
///
/// The four seconds are still unexplained — the agent's own timeout is an hour —
/// and this does not pretend to fix them. It fixes the part that does damage:
/// saying "it failed" about work that is going fine.
fn still_running_or(r: &remote::Remote, e: anyhow::Error) -> anyhow::Error {
    let Ok(p) = r.index_progress() else {
        return e;
    };
    if !p.running {
        return e;
    }
    let position = if p.total > 0 {
        format!("{} of {} files", p.done, p.total)
    } else {
        format!("{} files", p.done)
    };
    anyhow!(
        "lost the connection to the server, but the indexing run is STILL GOING \
         ({position}). Nothing was lost and nothing needs restarting — watch it \
         with `devctx status`, and start again only once it reports up to date.\n\
         \nThe connection error was: {e}"
    )
}

/// `devctx index` — run the indexing pipeline.
fn cmd_index(full: bool, branch: Option<String>) -> Result<()> {
    let cfg = load_project()?;
    // An explicit `--branch` wins; otherwise the project's declared default;
    // otherwise whatever is checked out, which is what the pipeline does with
    // `None`.
    let branch = branch.or_else(|| cfg.indexing.default_branch().map(str::to_string));
    if let Some(r) = remote::ensure_cli(&cfg)? {
        // The server does the work, so nothing local can drive the bar. Poll it
        // instead: elapsed seconds alone cannot tell a run that is nearly done
        // from one that has barely started, and on a large repository both look
        // exactly like a hang.
        let ticker = ServerProgress::start(r.clone(), "indexing on the server");
        let out = r.index(full, branch.as_deref());
        ticker.stop();
        match out {
            Ok(report) => {
                println!("{report}");
                // Not an `Ok`: the run did not finish, and a script chaining
                // `devctx index && …` must not carry on as if it had.
                if let Some(warning) = remote::index_cancelled(&report) {
                    bail!("{warning}");
                }
                compact_after_served_index(&cfg, &r, &report, full);
            }
            Err(e) => return Err(still_running_or(&r, e)),
        }
        return Ok(());
    }
    let root = project_root(&cfg)?;
    // The model loads only if a chunk needs embedding: a run that finds every
    // vector reusable (a `--full` over unchanged source) never pays the load.
    // The store's width and the model name are known from the registry.
    let settings = EmbedSettings::from_config(&cfg.embeddings);
    let dimension = configured_dimension(&cfg);
    let embedder = devctx_embed::LazyEmbedder::new(dimension, cfg.embeddings.model.clone(), || {
        eprintln!(
            "Loading embedder ({} / {})…",
            cfg.embeddings.model, cfg.embeddings.provider
        );
        Ok(Arc::from(create_provider(&settings)?))
    });
    let store = open_store(&cfg, dimension)?;
    let fingerprint = devctx_embed::embedding_fingerprint(&settings, dimension);

    let progress = IndexBar::new();
    let res = index_run(IndexRequest {
        store: &store,
        embedder: &embedder,
        repo_root: &root,
        incremental: !full,
        model_name: &cfg.embeddings.model,
        progress: Some(&progress),
        paths: None,
        exclude: &cfg.indexing.effective_excludes(),
        branch: branch.as_deref(),
        hnsw: cfg.storage.hnsw.then_some(cfg.storage.metric.as_str()),
        embed_fingerprint: &fingerprint,
    })?;
    progress.finish();
    devctx_mcp::state::report_index(&store, &root, &res);

    println!(
        "Indexed {} ({}) @ {}",
        cfg.project.name,
        res.branch,
        short_commit(&res.commit)
    );
    println!(
        "  {} ({} files, {} skipped, {} deleted, {} pruned, {} renamed)",
        if res.full_reindex {
            "full reindex"
        } else {
            "incremental"
        },
        res.files_indexed + res.files_unchanged,
        res.files_skipped,
        res.files_deleted,
        res.files_pruned,
        res.files_renamed,
    );
    // Named because the saving is the entire argument for keeping several
    // branches indexed, and a saving nobody can see is one nobody can tell has
    // stopped working.
    if res.files_copied > 0 {
        println!(
            "  {} of those were copied from another branch, not embedded",
            res.files_copied
        );
    }
    if res.files_unchanged > 0 {
        println!(
            "  {} of those were unchanged, nothing written for them",
            res.files_unchanged
        );
    }
    if res.chunks_reused > 0 {
        println!(
            "  {} chunks reused without re-embedding (same text, same model)",
            res.chunks_reused
        );
    }
    println!("  {} symbols, {} chunks stored", res.symbols, res.chunks);
    if res.edges_discarded > 0 || res.edges_unresolved > 0 {
        println!(
            "  graph: {} calls discarded in the branch (untypable receiver, name not in the \
             repository), \
             {} calls undecided",
            res.edges_discarded, res.edges_unresolved
        );
    }
    if res.extractor_stale {
        println!("  index built by an older extractor; run `devctx index --full` to rebuild it");
    }

    // The pipeline owns the HNSW index (`IndexRequest.hnsw`): it creates it when
    // missing and rebuilds it when this run took it down. Here, only say so.
    if cfg.storage.hnsw {
        let wanted = devctx_store::normalize_metric(&cfg.storage.metric);
        if store.hnsw_metric().as_deref() == Some(wanted) {
            println!("  HNSW index ready (VSS, metric {wanted})");
        } else {
            eprintln!(
                "  HNSW requested but not built (the VSS extension is unavailable, or the \
                 server is stopping); using brute-force"
            );
        }
    }
    // The pipeline rebuilds a BM25 index it took down; build one here only
    // when it is not there.
    if cfg.storage.fts && store.has_fts() {
        println!("  FTS index ready (BM25)");
    } else if cfg.storage.fts {
        if store.rebuild_fts()? {
            println!("  FTS index ready (BM25)");
        } else {
            eprintln!("  FTS requested but the FTS extension is unavailable");
        }
    }
    if res.full_reindex && !res.cancelled {
        let report = store.memory_report();
        let hnsw = (report.hnsw_estimated_bytes(), report.hnsw_present);
        // The compaction needs the file to itself.
        drop(store);
        compact_cli::after_full_index(&cfg, full, res.compaction.as_deref(), None, hnsw);
    }
    Ok(())
}

/// After a full run on the server: compact if it left the upgrade's note
/// (PLAN-009 TASK-018). Never fails the run.
fn compact_after_served_index(
    cfg: &ProjectConfig,
    r: &remote::Remote,
    report: &str,
    requested_full: bool,
) {
    let v: serde_json::Value = serde_json::from_str(report).unwrap_or_default();
    if !v["full_reindex"].as_bool().unwrap_or(false) {
        return;
    }
    let hnsw = r
        .status()
        .map(|raw| compact_cli::hnsw_from_status(&raw))
        .unwrap_or((None, false));
    compact_cli::after_full_index(cfg, requested_full, v["compaction"].as_str(), Some(r), hnsw);
}

/// `devctx repair` — rebuild an index whose constraints no longer match its rows.
///
/// A server killed without closing its connection leaves a write-ahead log, and
/// DuckDB's replay of one does not restore the ART index behind a `PRIMARY KEY`
/// or `UNIQUE`. Everything still reads correctly; the first delete does not, and
/// since indexing begins by deleting, the repository can no longer be reindexed.
/// Rebuilding each table from its own rows puts the two back in agreement.
/// Open an index whose write-ahead log will not replay, by setting the log
/// aside first.
///
/// `repair` could not repair the case it exists for. To rebuild anything it has
/// to open the database; opening replays the WAL; and a WAL left by a process
/// killed mid-write is exactly what fails to replay:
///
/// ```text
/// Cannot drop entry "fts_main_vectors" because there are entries that depend
/// on it. Use DROP...CASCADE to drop all dependents.
/// ```
///
/// So the command that was supposed to be the safety net reported the same
/// error as everything else, and the only way through was to move the file by
/// hand. That is what this does — with the moving named out loud, because it
/// throws work away: whatever the WAL held that had not been checkpointed is
/// gone, and the honest thing is to say so rather than present a silent rescue.
/// In practice that is index writes, which `devctx index` regenerates; memories
/// live through it, having been checkpointed when they were written —
/// `devctx_memory::remember` checkpoints after every successful write, for
/// exactly this reason: unlike an index, a memory is not regenerable.
///
/// The log is renamed, never deleted. If setting it aside does not help either,
/// it goes back where it was: this must not be the step that makes a recoverable
/// database unrecoverable.
fn open_past_a_broken_wal(cfg: &ProjectConfig, path: &Path, first: anyhow::Error) -> Result<Store> {
    let wal = path.with_extension("duckdb.wal");
    if !wal.exists() {
        return Err(first);
    }
    let aside = path.with_extension(format!("duckdb.wal.unreplayable-{}", std::process::id()));
    println!("The index will not open, and it has a write-ahead log:");
    println!("  {first}");
    std::fs::rename(&wal, &aside).with_context(|| format!("setting aside {}", wal.display()))?;
    match open_store(cfg, DEFAULT_DIM) {
        Ok(store) => {
            println!("Opened with the log set aside, at {}.", aside.display());
            println!("  Uncheckpointed writes in it are lost — re-run `devctx index`.");
            println!("  Memories are checkpointed when written and are not affected.");
            Ok(store)
        }
        Err(second) => {
            // Put it back: a database that would not open either way is still
            // the user's to recover, and it is not ours to leave dismantled.
            let _ = std::fs::rename(&aside, &wal);
            Err(second.context("the index does not open with its log set aside either"))
        }
    }
}

fn cmd_repair() -> Result<()> {
    let cfg = load_project()?;
    let path = cfg.db_path();
    if !path.exists() {
        println!("Nothing to repair: no index at {}.", path.display());
        return Ok(());
    }
    // The rebuild drops and recreates tables, so nothing else may hold the file.
    if remote::reclaim_db(&cfg) {
        println!("Stopped the server holding this index.");
    }
    // Any dimension opens an existing database — the schema is only created when
    // absent — and the rebuild reads the real width off the stored column.
    let store = match open_store(&cfg, DEFAULT_DIM) {
        Ok(s) => s,
        Err(e) => open_past_a_broken_wal(&cfg, &path, e)?,
    };
    let dim = store.stored_dimension()?;
    println!("Repairing {}…", path.display());
    let repaired = store.rebuild_indexes()?;
    println!(
        "  rebuilt {} table{} ({})",
        repaired.len(),
        if repaired.len() == 1 { "" } else { "s" },
        repaired.join(", ")
    );
    match dim {
        Some(d) => println!("  vector width preserved: {d}"),
        None => println!("  no vectors table was present"),
    }
    println!("Run `devctx index` to confirm.");
    Ok(())
}

/// `devctx compact` (PLAN-009 TASK-018, Paso 4).
fn cmd_compact(dry_run: bool, force: bool, keep_original: bool) -> Result<()> {
    use devctx_store::compact;
    let cfg = load_project()?;
    let db = cfg.db_path();
    if !db.exists() {
        println!("Nothing to compact: no index at {}.", db.display());
        return Ok(());
    }
    // The numbers come from the server when one holds the file (opening it
    // here would fail), or from a read-only look that writes nothing.
    let server = remote::discover(&cfg);
    let (usage, bytes, hnsw_bytes, hnsw, fts, note) = match &server {
        Some(r) => {
            let v: serde_json::Value =
                serde_json::from_str(&r.status()?).context("parsing the server's status")?;
            let c = &v["compaction"];
            let usage = compact::BlockUsage {
                block_size: c["block_size"].as_u64().unwrap_or(0),
                used: c["used_blocks"].as_u64().unwrap_or(0),
                free: c["free_blocks"].as_u64().unwrap_or(0),
            };
            let (hb, hp) = compact_cli::hnsw_from_status(&v.to_string());
            (
                usage,
                std::fs::metadata(&db)?.len(),
                hb,
                hp,
                false,
                c["note"].as_str().map(str::to_string),
            )
        }
        None => {
            let i = compact::inspect(&db).map_err(|e| anyhow!("{e}"))?;
            (
                i.usage,
                i.bytes,
                i.hnsw_bytes,
                i.hnsw.is_some(),
                i.fts,
                i.note,
            )
        }
    };
    let total = usage.used + usage.free;
    println!(
        "{}: {} MiB, {} blocks in use and {} free ({:.0} %){}",
        db.display(),
        bytes.div_ceil(1 << 20),
        usage.used,
        usage.free,
        if total > 0 {
            100.0 * usage.free as f64 / total as f64
        } else {
            0.0
        },
        note.map(|n| format!(", compaction note: {n}"))
            .unwrap_or_default()
    );
    println!(
        "  a compaction would leave about {} MiB",
        (usage.used * usage.block_size).div_ceil(1 << 20)
    );
    let pre = compact::preflight_for(
        &db,
        hnsw_bytes,
        &compact::SystemProbe::default(),
        keep_original,
    );
    if !keep_original {
        println!(
            "  with --keep-original the original stays allocated too: about {} MiB of disk",
            bytes.saturating_mul(2).div_ceil(1 << 20)
        );
    }
    match &pre {
        Ok(p) => println!(
            "  checks pass: {} MiB of disk available{}, about {} MiB of memory needed",
            p.disk_available
                .map_or("?".into(), |d| d.div_ceil(1 << 20).to_string()),
            p.memory_available.map_or(String::new(), |m| format!(
                " and {} MiB of memory",
                m.div_ceil(1 << 20)
            )),
            p.memory_needed.div_ceil(1 << 20)
        ),
        // Said once: outside --dry-run the error itself ends the command.
        Err(e) if dry_run => println!("  it would not run: {e}"),
        Err(_) => {}
    }
    if dry_run {
        println!("--dry-run: nothing was changed.");
        return Ok(());
    }
    if usage.free == 0 && !force {
        println!(
            "Nothing to give back (no free blocks); `devctx compact --force` rewrites it anyway."
        );
        return Ok(());
    }
    pre.map_err(|e| anyhow!("{e}"))?;
    compact::check_extensions(hnsw, fts).map_err(|e| anyhow!("{e}"))?;
    if server.is_some() {
        println!(
            "Stopping the server of {} while the index is rewritten…",
            cfg.project.name
        );
    }
    match remote::reclaim_db_report(&cfg) {
        remote::Reclaim::NotStopped(why) => bail!(
            "the server holding the index could not be stopped ({why}); stop it with \
             `devctx serve --stop` (or by hand) and run `devctx compact` again"
        ),
        remote::Reclaim::Killed => eprintln!(
            "· the server had to be killed; its write-ahead log is folded in before compacting"
        ),
        remote::Reclaim::Stopped | remote::Reclaim::NoServer => {}
    }
    let mut opts = compact::CompactOptions::new("manual");
    // Asked for explicitly: a WAL left behind is folded first (the preparation
    // of the protocol's point 2), not a reason to stop.
    opts.fold_wal = true;
    opts.keep_original = keep_original;
    opts.hnsw_bytes = hnsw_bytes;
    opts.dim_hint = configured_dimension(&cfg);
    compact_cli::run(&cfg, &db, opts).map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

/// Placeholder width for opening a database that already exists. The schema is
/// created only when absent, so this never reaches disk in that case.
const DEFAULT_DIM: usize = 768;

/// `devctx search` — vector / keyword / hybrid search, then optional rerank.
#[allow(clippy::too_many_arguments)]
fn cmd_search(
    query: String,
    limit: usize,
    language: Option<String>,
    format: OutputFormat,
    no_rerank: bool,
    keyword: bool,
    hybrid: bool,
    sel: devctx_search::KindSel,
) -> Result<()> {
    let cfg = load_project()?;
    // Validate before anything starts a server or loads a model.
    let mut rank = sel
        .options(cfg.search.penalty)
        .map_err(|e| anyhow::anyhow!(e))?;
    if let Some(r) = remote::ensure_cli(&cfg)? {
        let mode = if hybrid {
            "hybrid"
        } else if keyword {
            "keyword"
        } else {
            "vector"
        };
        let json = r.search(&query, limit, language.as_deref(), mode, !no_rerank, &sel)?;
        print_remote_search(&json, format)?;
        return Ok(());
    }
    let filter = SearchFilter {
        languages: language.into_iter().collect(),
        exclude_deletions: true,
        ..Default::default()
    };

    let mode = if hybrid {
        SearchMode::Hybrid
    } else if keyword {
        SearchMode::Keyword
    } else {
        SearchMode::Vector
    };

    // Keyword-only search needs no embedding model; vector/hybrid do.
    let embedder = if mode == SearchMode::Keyword {
        None
    } else {
        Some(build_embedder(&cfg)?)
    };
    let dim = embedder
        .as_ref()
        .map(|e| e.dimension())
        .unwrap_or_else(|| configured_dimension(&cfg));
    let store = open_store(&cfg, dim)?;
    // Hybrid centrality (PLAN-009 TASK-010) under the MCP's rule: only from
    // a current symbol graph (review of TASK-010, MINOR 1).
    if mode == SearchMode::Hybrid {
        rank.centrality = devctx_mcp::state::local_centrality(
            &store,
            &project_root(&cfg)?,
            cfg.indexing.default_branch(),
            cfg.search.centrality(),
        );
    }

    // Rerank vector/hybrid results when enabled; keep keyword lightweight.
    let reranker = if !no_rerank && cfg.reranking.enabled && mode != SearchMode::Keyword {
        eprintln!("Loading reranker ({})…", cfg.reranking.model);
        Some(create_reranker(&RerankSettings {
            enabled: true,
            pool: cfg.reranking.pool,
            model: cfg.reranking.model.clone(),
            model_dir: (!cfg.reranking.model_dir.is_empty())
                .then(|| PathBuf::from(&cfg.reranking.model_dir)),
            device: cfg.reranking.device.with_env_override(),
        })?)
    } else {
        None
    };

    let hits = devctx_search::search_ranked(
        &store,
        &query,
        &filter,
        limit,
        mode,
        embedder.as_deref(),
        reranker.as_deref(),
        &rank,
    )?;

    let out = match format {
        OutputFormat::Table => render_table(&hits),
        OutputFormat::Json => render_json(&hits)?,
    };
    println!("{out}");
    Ok(())
}

// --- helpers ---

fn load_project() -> Result<ProjectConfig> {
    let cwd = std::env::current_dir().context("resolving current directory")?;
    let Some(cfg_path) = find_config_file(&cwd) else {
        bail!("No DevCtxEngine project found (run `devctx init` first).");
    };
    Ok(ProjectConfig::load(&cfg_path)?)
}

fn project_root(cfg: &ProjectConfig) -> Result<PathBuf> {
    if cfg.project.path.is_empty() {
        Ok(std::env::current_dir()?)
    } else {
        Ok(PathBuf::from(&cfg.project.path))
    }
}

fn build_embedder(cfg: &ProjectConfig) -> Result<Box<dyn EmbeddingProvider>> {
    let settings = EmbedSettings::from_config(&cfg.embeddings);
    Ok(create_provider(&settings)?)
}

fn open_store(cfg: &ProjectConfig, dim: usize) -> Result<Store> {
    let path = cfg.db_path();
    Store::open(&path, dim).map_err(|e| {
        let text = format!("{e:#}");
        if remote::is_lock_error(&text) {
            anyhow::anyhow!(remote::lock_message(cfg, &text))
        } else {
            e.into()
        }
    })
}

/// Project name for memory scoping (config name, else db-derived fallback).
fn project_name(cfg: &ProjectConfig) -> String {
    if !cfg.project.name.is_empty() {
        cfg.project.name.clone()
    } else {
        "default".to_string()
    }
}

/// Current epoch seconds as a string (memory timestamp).
fn now_epoch() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_default()
}

/// The store's vector dimension for the configured model, without loading it.
fn configured_dimension(cfg: &ProjectConfig) -> usize {
    devctx_embed::dimension_for(&cfg.embeddings.provider, &cfg.embeddings.model)
}

/// A one-line snippet of `text`, truncated to `max` chars.
fn snippet(text: &str, max: usize) -> String {
    let line = text.split('\n').next().unwrap_or("").trim();
    if line.chars().count() > max {
        let s: String = line.chars().take(max).collect();
        format!("{s}…")
    } else {
        line.to_string()
    }
}

fn short_commit(commit: &str) -> &str {
    if commit.len() >= 8 {
        &commit[..8]
    } else if commit.is_empty() {
        "(no commit)"
    } else {
        commit
    }
}

/// Compact JSON view of a search hit (excludes the raw vector).
#[derive(Serialize)]
struct SearchHitOut<'a> {
    score: f32,
    /// The retriever's score when `score` was rewritten (penalty, rerank).
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_score: Option<f32>,
    file: &'a str,
    start_line: i32,
    end_line: i32,
    symbol: &'a str,
    symbol_type: &'a str,
    level: &'a str,
    language: &'a str,
    /// `code` / `test` / `doc` / `config`, as the kind penalty judged it.
    kind: &'static str,
    text: &'a str,
}

fn hit_out(h: &SearchResult) -> SearchHitOut<'_> {
    let m = &h.point.metadata;
    SearchHitOut {
        score: h.score,
        raw_score: h.raw_score,
        file: &m.file,
        start_line: m.start_line,
        end_line: m.end_line,
        symbol: &m.symbol,
        symbol_type: &m.symbol_type,
        level: &m.chunk_level,
        language: &m.language,
        kind: devctx_core::path_kind(&m.file, &m.language).as_str(),
        text: &h.point.text,
    }
}

/// The `--format json` answer: the object of the output contract
/// (`devctx_core::hits`), `{ "results": [...] }`, like the server's `/search`.
fn render_json(hits: &[SearchResult]) -> Result<String> {
    let results: Vec<SearchHitOut> = hits.iter().map(hit_out).collect();
    Ok(serde_json::to_string_pretty(
        &serde_json::json!({ "results": results }),
    )?)
}

/// One line saying what an answer left out, from its `omitted` note
/// (`{count, reason, next_offset?}`); `None` when nothing was.
fn omitted_line(omitted: Option<&serde_json::Value>) -> Option<String> {
    let o = omitted?;
    let count = o.get("count").and_then(|c| c.as_u64()).filter(|c| *c > 0)?;
    let reason = o.get("reason").and_then(|r| r.as_str()).unwrap_or("budget");
    let more = match o.get("next_offset").and_then(|n| n.as_u64()) {
        Some(n) => format!("; next offset {n}"),
        None => String::new(),
    };
    Some(format!("Note: {count} more left out ({reason}){more}"))
}

/// Render a server's `/search` JSON response in the requested output format,
/// matching the local table layout so routing is transparent.
fn print_remote_search(json: &str, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => {
            // The contract is an object; a server older than 0.9 sends a bare
            // array when it has nothing to add, so wrap it.
            match serde_json::from_str::<serde_json::Value>(json) {
                Ok(serde_json::Value::Array(results)) => println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "results": results }))?
                ),
                _ => println!("{json}"),
            }
        }
        OutputFormat::Table => {
            let hits: serde_json::Value = serde_json::from_str(json)?;
            // The object of the output contract, or the bare array of a server
            // older than 0.9; `search_hits` reads both.
            let answer = devctx_core::search_hits(&hits);
            if let Some(f) = &answer.branch_fallback {
                println!("Note: answered from another branch: {f}");
            }
            if let Some(w) = &answer.warning {
                println!(
                    "Warning: {}",
                    w.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| w.to_string())
                );
            }
            if let Some(line) = omitted_line(answer.omitted.as_ref()) {
                println!("{line}");
            }
            if answer.hits.is_empty() {
                println!("No results.");
                return Ok(());
            }
            for h in answer.hits {
                let s = |k| h.get(k).and_then(|v| v.as_str()).unwrap_or("");
                let i = |k| h.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
                let sym = if s("symbol").is_empty() {
                    "-"
                } else {
                    s("symbol")
                };
                println!(
                    "{:.3}  {}:{}-{}  {} [{}]",
                    h.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    s("file"),
                    i("start_line"),
                    i("end_line"),
                    sym,
                    s("level"),
                );
            }
        }
    }
    Ok(())
}

fn render_table(hits: &[SearchResult]) -> String {
    if hits.is_empty() {
        return "No results.".to_string();
    }
    let mut s = String::new();
    for h in hits {
        let m = &h.point.metadata;
        let symbol = if m.symbol.is_empty() { "-" } else { &m.symbol };
        s.push_str(&format!(
            "{:.3}  {}:{}-{}  {} [{}]\n",
            h.score, m.file, m.start_line, m.end_line, symbol, m.chunk_level
        ));
    }
    s.pop();
    s
}

#[cfg(test)]
mod tests {
    /// Review of TASK-014, MINOR 6: `devctx skeleton <file>` reads `file`
    /// from where it is typed, like any shell command: relative to the
    /// working directory, sent relative to the repository root.
    #[test]
    fn a_skeleton_path_is_relative_to_the_working_directory() {
        use std::path::Path;
        let root = Path::new("/r/repo");
        assert_eq!(
            super::skeleton_file_arg(Path::new("/r/repo/web"), root, "src/x.ts"),
            "web/src/x.ts"
        );
        assert_eq!(
            super::skeleton_file_arg(Path::new("/r/repo/web"), root, "../crates/a.rs"),
            "crates/a.rs"
        );
        assert_eq!(
            super::skeleton_file_arg(Path::new("/r/repo"), root, "./a.rs"),
            "a.rs"
        );
        // Outside the repository, or absolute: as typed (the tool decides).
        assert_eq!(
            super::skeleton_file_arg(Path::new("/elsewhere"), root, "a.rs"),
            "a.rs"
        );
        assert_eq!(
            super::skeleton_file_arg(Path::new("/r/repo/web"), root, "/r/repo/a.rs"),
            "/r/repo/a.rs"
        );
        assert_eq!(
            super::skeleton_file_arg(Path::new("/r/repo/web"), root, "../../x.rs"),
            "../../x.rs"
        );
    }

    /// Review of TASK-013, MINOR 3: a lower-bound total reads `>= N`.
    #[test]
    fn a_partial_traverse_total_reads_as_a_floor() {
        let v = serde_json::json!({ "total": 300, "next_offset": 50 });
        assert_eq!(
            traverse_page_note(&v).unwrap(),
            "· 300 node(s) in all; --offset 50 shows the next page"
        );
        let v =
            serde_json::json!({ "total": 300, "next_offset": 50, "total_is_lower_bound": true });
        assert!(traverse_page_note(&v).unwrap().contains(">= 300"));
        assert!(traverse_page_note(&serde_json::json!({ "total": 3 })).is_none());
    }
    /// TASK-017 item 6: the rule for the `model_dir` `init` records.
    #[test]
    fn a_model_that_needs_files_never_gets_an_empty_model_dir() {
        use super::{model_files, ModelFiles};
        use std::path::PathBuf;
        let on_disk = || Some(PathBuf::from("/m/ml-granite"));
        assert_eq!(
            model_files(true, "", None, false),
            ModelFiles::Ready("".into())
        );
        assert_eq!(
            model_files(false, "/x", None, false),
            ModelFiles::Ready("/x".into())
        );
        assert_eq!(
            model_files(false, "", on_disk(), false),
            ModelFiles::Ready("/m/ml-granite".into())
        );
        assert_eq!(model_files(false, "", None, true), ModelFiles::Fetch);
        // Offline (or no one to ask): no files and no way to get them.
        assert_eq!(model_files(false, "", None, false), ModelFiles::Missing);
    }

    /// m-5: `init` downloads hundreds of MB only where someone is there to
    /// want it, and never against an offline setting.
    #[test]
    fn init_downloads_model_files_only_when_it_may() {
        use devctx_core::config::Offline::{Auto, False, True};
        // (offline, yes, --download, tty) -> may download
        assert!(
            may_download(Auto, false, false, true),
            "a person at a terminal"
        );
        assert!(!may_download(Auto, false, false, false), "a script");
        assert!(
            !may_download(Auto, true, false, true),
            "--yes alone asks nothing, fetches nothing"
        );
        assert!(!may_download(Auto, true, false, false), "CI with --yes");
        assert!(
            may_download(False, true, true, false),
            "explicit --download"
        );
        // Offline wins over everything, an explicit flag included.
        assert!(!may_download(True, false, true, true));
        assert!(!may_download(True, true, true, false));
    }

    #[test]
    fn a_missing_model_is_deferred_when_fetching_and_refused_otherwise() {
        let _guard = TempModelCache::new();
        let base = devctx_core::config::Embeddings::default();
        let err = choose_model("ml-granite", &base, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("devctx models --download ml-granite"), "{err}");
        let deferred = choose_model("ml-granite", &base, true).unwrap();
        assert_eq!(deferred.model, "ml-granite");
        assert!(
            deferred.model_dir.is_empty(),
            "downloaded later, after confirming"
        );
        // Built-in models never need files.
        assert!(choose_model("minilm-l6", &base, false)
            .unwrap()
            .model_dir
            .is_empty());
    }

    /// Points the model cache at an empty directory for one test.
    struct TempModelCache(std::path::PathBuf);
    impl TempModelCache {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("devctx_main_mc_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            std::env::set_var("DEVCTX_MODEL_CACHE", &d);
            TempModelCache(d)
        }
    }
    impl Drop for TempModelCache {
        fn drop(&mut self) {
            std::env::remove_var("DEVCTX_MODEL_CACHE");
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The defect that hid the longest, in the cheapest possible form.
    ///
    /// `local_recall` read the server's answer with `as_array()`. `/recall`
    /// returns `{"memories": [...]}`, so it was always `None` and every recall
    /// made while a server was running reported nothing — one project held
    /// sixteen memories and answered "No memories." Nothing failed and nothing
    /// logged, because an empty result is a perfectly ordinary answer.
    ///
    /// The integration test that covers this path needs an embedding model and
    /// is `#[ignore]`d, which is to say it protects nobody by default. This one
    /// costs nothing and runs every time, because the bug was never about
    /// embeddings: it was about believing a payload had a shape nobody checked.
    #[test]
    fn memories_are_read_from_either_shape() {
        let object = serde_json::json!({
            "memories": [{"id": "m1"}, {"id": "m2"}],
            "omitted_for_budget": { "count": 3 }
        });
        assert_eq!(
            memories_of(&object).unwrap().len(),
            2,
            "the object form is what the server actually returns"
        );

        let array = serde_json::json!([{"id": "m1"}]);
        assert_eq!(
            memories_of(&array).unwrap().len(),
            1,
            "the bare array still works, so neither shape is assumed"
        );

        // A legitimately empty answer still reads as empty.
        assert!(memories_of(&serde_json::json!({"memories": []}))
            .unwrap()
            .is_empty());
    }

    /// The regression this closes: a shape nobody expected used to fall
    /// through to `unwrap_or_default()` and read exactly like "no memories" —
    /// indistinguishable from the legitimately empty case above. It must now
    /// be an error a caller can see, not a silent zero.
    #[test]
    fn an_unrecognized_shape_is_an_error_not_an_empty_result() {
        assert!(
            memories_of(&serde_json::json!({"hits": [{"id": "m1"}]})).is_err(),
            "an object with no `memories` field must not read as empty"
        );
        assert!(
            memories_of(&serde_json::json!({"memories": "not an array"})).is_err(),
            "a `memories` field that is not an array must not read as empty"
        );
        assert!(
            memories_of(&serde_json::json!("No memories.")).is_err(),
            "a bare string must not read as empty"
        );
    }

    use super::*;
    use devctx_core::{VectorMetadata, VectorPoint};

    fn hit(file: &str, symbol: &str, score: f32) -> SearchResult {
        SearchResult {
            score,
            raw_score: None,
            point: VectorPoint {
                id: "id".into(),
                vector: vec![],
                text: "fn foo() {}".into(),
                metadata: VectorMetadata {
                    file: file.into(),
                    symbol: symbol.into(),
                    symbol_type: "function".into(),
                    chunk_level: "function".into(),
                    start_line: 3,
                    end_line: 7,
                    ..Default::default()
                },
            },
        }
    }

    #[test]
    fn table_renders_rows() {
        let out = render_table(&[hit("src/a.rs", "foo", 0.9421)]);
        assert!(out.contains("0.942"));
        assert!(out.contains("src/a.rs:3-7"));
        assert!(out.contains("foo [function]"));
    }

    #[test]
    fn empty_table_message() {
        assert_eq!(render_table(&[]), "No results.");
    }

    #[test]
    fn json_excludes_vector_and_has_fields() {
        let out = render_json(&[hit("src/a.rs", "foo", 0.5)]).unwrap();
        assert!(out.contains("\"file\": \"src/a.rs\""));
        assert!(out.contains("\"symbol\": \"foo\""));
        assert!(out.contains("\"start_line\": 3"));
        assert!(!out.contains("vector"));
    }

    /// `--format json` is the object of the output contract, never a bare array.
    #[test]
    fn json_is_an_object_with_results() {
        let out = render_json(&[hit("src/a.rs", "foo", 0.5)]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v.is_object(), "{out}");
        assert_eq!(v["results"].as_array().unwrap().len(), 1);
        let empty: serde_json::Value = serde_json::from_str(&render_json(&[]).unwrap()).unwrap();
        assert_eq!(empty["results"], serde_json::json!([]));
    }

    #[test]
    fn omitted_line_names_count_reason_and_next_page() {
        let o = serde_json::json!({"count": 25, "reason": "limit", "next_offset": 20});
        assert_eq!(
            omitted_line(Some(&o)).unwrap(),
            "Note: 25 more left out (limit); next offset 20"
        );
        let b = serde_json::json!({"count": 2, "reason": "budget"});
        assert_eq!(
            omitted_line(Some(&b)).unwrap(),
            "Note: 2 more left out (budget)"
        );
        assert!(omitted_line(Some(&serde_json::json!({"count": 0}))).is_none());
        assert!(omitted_line(None).is_none());
    }

    #[test]
    fn short_commit_truncates() {
        assert_eq!(short_commit("0123456789abcdef"), "01234567");
        assert_eq!(short_commit(""), "(no commit)");
    }
}
