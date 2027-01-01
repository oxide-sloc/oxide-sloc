// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026-2027 Nima Shafie <nimzshafie@gmail.com>
#![allow(clippy::multiple_crate_versions)]

use std::fmt::Write as FmtWrite;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{MultiPart, SinglePart, header::ContentType},
    transport::smtp::authentication::Credentials,
};
use tracing_subscriber::EnvFilter;

use sloc_config::{AppConfig, BlankInBlockCommentPolicy, ContinuationLinePolicy, MixedLinePolicy};
use sloc_core::{
    AnalysisRun, BaselineEntry, BaselineStore, BatchEntry, BatchIndex, BatchItemResult,
    ScanComparison, ScanRegistry, ScanSummarySnapshot, analyze, check_against_baseline,
    compute_delta, execute_run_prune, parse_batch_manifest, plan_run_prune, read_json,
    resolve_baselines_path, resolve_output_root, resolve_registry_path, rotated_log_paths,
    write_json,
};
use sloc_git::{clone_or_fetch, create_worktree, destroy_worktree, get_sha};
use sloc_report::{
    CodeScanOptions, render_batch_index_html, render_html, write_bitbucket, write_cloc_json,
    write_codeclimate, write_csv, write_diff_csv, write_html, write_html_with_pdf_link,
    write_pdf_from_run, write_sarif, write_xlsx,
};

mod atlassian;
use atlassian::{AtlassianTier, atlassian_auth, atlassian_ssrf_check, detect_tier};

// ── ANSI color helpers ────────────────────────────────────────────────────────

fn color_enabled() -> bool {
    std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").map_or(true, |t| t != "dumb")
}

macro_rules! paint {
    ($enabled:expr_2021, $code:expr_2021, $val:expr_2021) => {
        if $enabled {
            format!("\x1b[{}m{}\x1b[0m", $code, $val)
        } else {
            $val.to_string()
        }
    };
}

// ── CLI definition ────────────────────────────────────────────────────────────

#[derive(Debug, Parser)]
#[command(name = "oxide-sloc", version)]
#[command(about = "Cross-platform source line analysis tool")]
#[command(
    long_about = "Cross-platform source line analysis tool.\n\nRun `oxide-sloc <PATH>` to analyze a directory and print a per-language table.\nRun without arguments to start the web UI on http://127.0.0.1:4317."
)]
#[command(args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Directory to analyze when no subcommand is given - a shorthand for
    /// `oxide-sloc analyze <PATH>` that prints a per-language table (like
    /// `tokei`/`scc`). With no path and no subcommand, the web UI starts instead.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Scan one or more directories and count source lines
    Analyze(Box<AnalyzeArgs>),
    /// Scan a queue of projects (a directory of projects or a manifest file),
    /// each as its own run, and write per-project reports plus a combined index.
    Batch(BatchArgs),
    /// Re-render a report from a saved JSON result (no re-scan)
    Report(ReportArgs),
    /// Compare two saved JSON results and show the delta
    Diff(DiffArgs),
    /// Start the web UI (default when no subcommand given).
    /// Use --server for multi-user LAN access; without it, CORS restricts API calls to localhost only.
    Serve(ServeArgs),
    /// Generate a starter .oxide-sloc.toml config file
    Init(InitArgs),
    /// Validate a config file: parse TOML, check paths/globs, logo, accent colour, and profiles
    Validate(ValidateArgs),
    /// Deliver a saved report via SMTP or webhook
    Send(Box<SendArgs>),
    /// Materialize a saved JSON result into the local web-UI run layout under an
    /// output directory, registering it in registry.json so the web UI's Compare /
    /// "Scan Delta" page can pick it up. Ideal for dropping CI results into a user's
    /// local `out/web/`.
    Bundle(BundleArgs),
    /// Clone a repository and scan it at a specific branch, tag, or commit SHA
    GitScan(GitScanArgs),
    /// Scan two git refs and emit a comparison (diff) report
    GitCompare(GitCompareArgs),
    /// Poll a repository branch for changes and scan on every new commit
    Watch(WatchArgs),
    /// Reclaim disk: delete old scan artifacts and rotate/remove log files.
    /// Runs as the local user against the output tree - no server or login needed.
    /// Dry-run by default; pass --yes to actually delete.
    Prune(PruneArgs),
    /// Post an SLOC diff comment to a pull request on GitHub, GitLab, or Bitbucket.
    /// Designed to be called from Jenkins post-build steps and CI pipelines.
    #[command(name = "pr-comment")]
    PrComment(PrCommentArgs),
    /// Post an SLOC summary to a Jira issue (comment, remote link, or custom field).
    /// Targets on-premises Jira Server/Data Center (built-in REST, no marketplace app);
    /// Atlassian Cloud is auto-detected as a fallback. Designed for CI pipelines.
    Jira(JiraArgs),
    /// Post an SLOC build status to a Bitbucket commit.
    /// Targets on-premises Bitbucket Server/Data Center (built-in REST); Bitbucket
    /// Cloud is auto-detected as a fallback. Designed for CI pipelines.
    #[command(name = "bitbucket-status")]
    BitbucketStatus(BitbucketStatusArgs),
    /// Verify the integrity of a hash-chained audit log.
    /// Recomputes each record's keyed MAC and checks the chain links; reports the
    /// first altered/removed record. Requires the same key used when writing
    /// (`SLOC_AUDIT_HMAC_KEY`, or pass `--key`).
    #[command(name = "verify-audit")]
    VerifyAudit(VerifyAuditArgs),
    /// Probe a running oxide-sloc server's health endpoint and exit 0 (healthy)
    /// or 1 (unreachable / non-2xx). Intended for container and orchestrator
    /// health checks (e.g. Docker HEALTHCHECK).
    Healthz(HealthzArgs),
    /// Print shell completion script to stdout.
    /// Source the output to enable tab-completion for the current shell session.
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

// ── healthz ─────────────────────────────────────────────────────────────────--

#[derive(Debug, Args)]
struct HealthzArgs {
    /// URL to probe. Defaults to `http://<SLOC_BIND host:port or 127.0.0.1:4317>/healthz`.
    #[arg(long, value_name = "URL")]
    url: Option<String>,

    /// Request timeout in seconds.
    #[arg(long, default_value_t = 5, value_name = "SECS")]
    timeout: u64,
}

// ── verify-audit ──────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct VerifyAuditArgs {
    /// Path to the audit log to verify. Defaults to `$SLOC_AUDIT_LOG`.
    #[arg(value_name = "PATH")]
    log: Option<PathBuf>,

    /// Integrity key. Defaults to `$SLOC_AUDIT_HMAC_KEY`.
    #[arg(long, value_name = "KEY")]
    key: Option<String>,
}

// ── analyze ───────────────────────────────────────────────────────────────────

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Args, Default)]
struct AnalyzeArgs {
    /// One or more directories to scan
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,

    /// Load configuration from a TOML file
    #[arg(long)]
    config: Option<PathBuf>,

    /// Write JSON result to this path
    #[arg(long, short = 'j', value_name = "PATH")]
    json_out: Option<PathBuf>,

    /// Write HTML report to this path
    #[arg(long, short = 'H', value_name = "PATH")]
    html_out: Option<PathBuf>,

    /// Write PDF report to this path (pure Rust, no browser required)
    #[arg(long, value_name = "PATH")]
    pdf_out: Option<PathBuf>,

    /// Override the git branch recorded in the report (useful in CI where HEAD
    /// is detached and automatic detection yields nothing)
    #[arg(long, value_name = "BRANCH")]
    git_branch: Option<String>,

    /// Write CSV summary to this path
    #[arg(long, short = 'c', value_name = "PATH")]
    csv_out: Option<PathBuf>,

    /// Write Excel (.xlsx) workbook to this path
    #[arg(long, short = 'x', value_name = "PATH")]
    xlsx_out: Option<PathBuf>,

    /// Write the full web-UI artifact bundle into --out-dir using canonical
    /// filenames: result.json, report.html, report.pdf, report.csv, report.xlsx,
    /// and scan-config.json. Shorthand for passing all six --*-out flags at once,
    /// giving the same output set as a GUI run. Explicit --*-out flags still win
    /// per format, so you can redirect one and bundle the rest. Requires --out-dir.
    #[arg(long, requires = "out_dir")]
    all_formats: bool,

    /// Emit the complete standalone CI bundle into --out-dir: every --all-formats
    /// artifact PLUS a machine-readable summary.json, a self-contained CI dashboard
    /// (index.html), a Jenkins-CSP-compatible HTML report (csp/ with externalized
    /// CSS/JS), and a local-import/compare bundle (import/). The whole directory can
    /// be archived and published by Jenkins HTML Publisher with no helper scripts.
    /// Requires --out-dir.
    #[arg(long, requires = "out_dir")]
    ci_bundle: bool,

    /// Output directory for the --all-formats / --ci-bundle bundle (created if missing).
    #[arg(long, value_name = "DIR")]
    out_dir: Option<PathBuf>,

    /// Open the HTML report in your browser AND reveal the output folder in your
    /// file manager once the scan finishes. If no output target is given
    /// (--html-out / --out-dir / --all-formats / any --*-out), the full report
    /// bundle is first written to
    /// Desktop/oxide-sloc-reports/<project>-<timestamp>/ so results land
    /// somewhere predictable instead of inside the repo.
    #[arg(long)]
    open: bool,

    /// Suppress all output except errors
    #[arg(long, short = 'q')]
    quiet: bool,

    /// Exit with code 2 if any warnings are emitted
    #[arg(long)]
    fail_on_warnings: bool,

    /// Exit with code 3 if code lines fall below this threshold
    #[arg(long, value_name = "N")]
    fail_below: Option<u64>,

    /// Override mixed-line counting policy
    #[arg(long)]
    mixed_line_policy: Option<MixedLinePolicy>,

    /// Count Python docstrings as code rather than comments
    #[arg(long)]
    python_docstrings_as_code: bool,

    /// IEEE 1045-1992: override continuation-line counting policy
    #[arg(long)]
    continuation_line_policy: Option<ContinuationLinePolicy>,

    /// IEEE 1045-1992: override blank-line classification inside block comments
    #[arg(long)]
    blank_in_block_comment_policy: Option<BlankInBlockCommentPolicy>,

    /// IEEE 1045-1992 §4.2: exclude compiler directives (#include, #define, etc.) from
    /// code SLOC; they are tracked in raw counts but not added to effective code lines
    #[arg(long)]
    no_count_compiler_directives: bool,

    /// Ignore .gitignore / .ignore files
    #[arg(long)]
    no_ignore_files: bool,

    /// Scan EVERYTHING - the single switch to turn off every file filter at once.
    /// Equivalent to: --no-ignore-files plus clearing excluded_directories
    /// (.git/node_modules/target/vendor), scanning hidden/dotfiles, lifting the
    /// max_file_size_bytes cap, and disabling vendor/generated/minified/lockfile
    /// skipping. The only things still not counted are binary files (no SLOC applies)
    /// and unsupported languages. Explicit --include-glob / --exclude-glob still apply
    /// on top, so you can scan-all-but-one-tree. Symlinks stay unfollowed unless you
    /// also pass --follow-symlinks (to avoid cycles).
    #[arg(long, visible_alias = "scan-all")]
    all_files: bool,

    /// Follow symbolic links during discovery
    #[arg(long)]
    follow_symlinks: bool,

    /// Scan only this sub-folder of the project root (repeatable). Point PATH at the repo
    /// root (the folder with .git) and pass --subdir src --subdir crates/foo to analyze just
    /// those trees. Git detection, hotspots, attribution, and reported paths stay anchored at
    /// the root, so `src/main.rs` shows as `src/main.rs`. `..` segments are rejected.
    #[arg(long, value_name = "PATH", visible_alias = "only")]
    subdir: Vec<String>,

    /// Include only files matching this glob (repeatable)
    #[arg(long, value_name = "PATTERN")]
    include_glob: Vec<String>,

    /// Exclude files matching this glob (repeatable)
    #[arg(long, value_name = "PATTERN")]
    exclude_glob: Vec<String>,

    /// Restrict analysis to these languages (repeatable)
    #[arg(long, value_name = "LANG")]
    enabled_language: Vec<String>,

    /// Title shown in HTML / PDF / XLSX reports
    #[arg(long, value_name = "TITLE")]
    report_title: Option<String>,

    /// Include per-file breakdown in terminal output
    #[arg(long)]
    per_file: bool,

    /// Machine-readable key=value terminal output
    #[arg(long)]
    plain: bool,

    /// Detect git submodules and emit per-submodule breakdown
    #[arg(long)]
    submodule_breakdown: bool,

    /// Apply a named profile from the config file (e.g. --profile frontend).
    /// Profile sections override the base [discovery], [analysis], and [reporting]
    /// sections in their entirety; define them as [profiles.NAME] in the TOML
    /// (the singular [profile.NAME] spelling is also accepted).
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,

    /// Exit with code 4 if any SLOC budget threshold is exceeded.
    /// Thresholds are defined under [analysis.budget] in the config file or
    /// passed via --config.
    #[arg(long)]
    fail_on_budget: bool,

    /// Save this scan as a named baseline snapshot (stored in out/baselines.json).
    /// Use --fail-above-baseline to enforce growth limits against this snapshot later.
    #[arg(long, value_name = "NAME")]
    set_baseline: Option<String>,

    /// Exit with code 5 if code lines grew more than `MAX_DELTA_PCT` % vs. the named
    /// baseline. Omit --max-delta-pct to fail on any growth.
    #[arg(long, value_name = "NAME")]
    fail_above_baseline: Option<String>,

    /// Maximum allowed code-line growth percentage when used with --fail-above-baseline.
    #[arg(long, value_name = "PCT")]
    max_delta_pct: Option<f64>,

    /// Path to a coverage report to attach per-file line/function/branch coverage to the
    /// analysis output. Format is auto-detected: LCOV .info (lcov, gcov, cargo-llvm-cov),
    /// Cobertura XML, `JaCoCo` XML, coverage.py JSON, or Istanbul/NYC JSON.
    /// Can also be set via the `SLOC_COVERAGE_FILE` environment variable.
    #[arg(long, value_name = "FILE")]
    coverage_file: Option<PathBuf>,

    /// Column-width threshold for style N-col compliance reporting (default: 80).
    /// Supported values: 80, 100, 120 - controls the "N-Col Compliant" chip in reports.
    #[arg(long, value_name = "N")]
    style_col_threshold: Option<u16>,

    /// Git activity window in days for the Hotspots ranking (code lines × recent commits),
    /// computed from one `git log` pass. On by default (90); pass 0 to disable. Needs a git repo.
    #[arg(long, value_name = "DAYS")]
    activity_window: Option<u32>,

    /// Attribute per-author code ownership via `git blame` (code/comment/blank per contributor,
    /// same-email identities auto-merged, `.mailmap` honoured). **On by default**; adds one blame
    /// pass per file. Needs a git repo; ignored on non-git paths.
    #[arg(long)]
    attribution: bool,

    /// Disable per-author code-ownership attribution (it is on by default). Skips the `git blame`
    /// pass entirely - use on very large repositories where the blame pass is too slow.
    #[arg(long)]
    no_attribution: bool,

    /// Write scan configuration JSON to this path (records the effective settings used
    /// for this run - identical to the scan-config_*.json produced by the web UI).
    #[arg(long, value_name = "PATH")]
    scan_config_out: Option<PathBuf>,

    /// When --submodule-breakdown is set, write per-submodule HTML reports into
    /// this directory as sub_<name>.html (mirrors the web UI artifact layout).
    #[arg(long, value_name = "DIR")]
    sub_html_out_dir: Option<PathBuf>,

    /// Exclude duplicate files (identical content) from SLOC totals.
    /// Duplicate groups are always reported regardless of this flag.
    #[arg(long)]
    no_duplicates: bool,

    /// Show COCOMO I cost estimate in terminal output (person-months, schedule, team size).
    #[arg(long)]
    cocomo: bool,

    /// Show Logical SLOC (statement count) alongside physical line counts.
    #[arg(long)]
    lsloc: bool,

    /// Exit with code 6 if any file's cyclomatic complexity exceeds this threshold.
    #[arg(long, value_name = "N")]
    max_complexity: Option<u32>,

    /// Write a SARIF 2.1.0 report to this path. Ingested by GitHub code scanning and GitLab SAST;
    /// high-complexity files and per-file warnings surface as PR/MR annotations.
    #[arg(long, value_name = "PATH")]
    sarif_out: Option<PathBuf>,

    /// Write a GitLab Code Quality (Code Climate) JSON report to this path.
    #[arg(long, value_name = "PATH")]
    codeclimate_out: Option<PathBuf>,

    /// Write a Bitbucket Code Insights report ({ report, annotations }) to this path.
    #[arg(long, value_name = "PATH")]
    bitbucket_out: Option<PathBuf>,

    /// Write cloc-compatible JSON (header + SUM + per-language) to this path so cloc-consuming
    /// tooling accepts oxide-sloc output unchanged.
    #[arg(long, value_name = "PATH")]
    cloc_out: Option<PathBuf>,

    /// Per-file cyclomatic-complexity threshold used by the SARIF / Code Quality / Bitbucket
    /// code-scan reports. Defaults to --max-complexity when set, otherwise 25.
    #[arg(long, value_name = "N")]
    code_scan_complexity: Option<u32>,
}

// ── batch ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct BatchArgs {
    /// Batch source: a directory whose immediate subdirectories are each a
    /// project, OR a manifest file (plain-text `path[, profile]` per line, or a
    /// JSON array of `{path, profile?, label?, config?}` objects).
    #[arg(long, value_name = "PATH")]
    from: PathBuf,

    /// Directory to write per-project reports and the combined index into.
    /// Defaults to `out/batch`.
    #[arg(long, value_name = "DIR")]
    out_dir: Option<PathBuf>,

    /// Named profile from the config file to apply to every project that does
    /// not declare its own (file manifests may override this per entry).
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,

    /// Write a JSON result per project (always on if no other format is chosen)
    #[arg(long)]
    json: bool,

    /// Write an HTML report per project
    #[arg(long, short = 'H')]
    html: bool,

    /// Write a CSV summary per project
    #[arg(long, short = 'c')]
    csv: bool,

    /// Write an Excel workbook per project
    #[arg(long, short = 'x')]
    xlsx: bool,

    /// Maximum number of projects to scan concurrently (default 1)
    #[arg(long, default_value_t = 1, value_name = "N")]
    jobs: usize,

    /// Suppress the per-project progress line (still writes the index)
    #[arg(long, short = 'q')]
    quiet: bool,
}

// ── report ────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct ReportArgs {
    /// Path to a prior JSON result produced by `analyze --json-out`
    #[arg(value_name = "RESULT_JSON")]
    input: PathBuf,

    /// Write HTML report
    #[arg(long, short = 'H', value_name = "PATH")]
    html_out: Option<PathBuf>,

    /// Write PDF report
    #[arg(long, value_name = "PATH")]
    pdf_out: Option<PathBuf>,

    /// Write CSV summary
    #[arg(long, short = 'c', value_name = "PATH")]
    csv_out: Option<PathBuf>,

    /// Write Excel (.xlsx) workbook
    #[arg(long, short = 'x', value_name = "PATH")]
    xlsx_out: Option<PathBuf>,

    /// Write a SARIF 2.1.0 report (GitHub code scanning / GitLab SAST)
    #[arg(long, value_name = "PATH")]
    sarif_out: Option<PathBuf>,

    /// Write a GitLab Code Quality (Code Climate) JSON report
    #[arg(long, value_name = "PATH")]
    codeclimate_out: Option<PathBuf>,

    /// Write a Bitbucket Code Insights report ({ report, annotations })
    #[arg(long, value_name = "PATH")]
    bitbucket_out: Option<PathBuf>,

    /// Write cloc-compatible JSON (header + SUM + per-language)
    #[arg(long, value_name = "PATH")]
    cloc_out: Option<PathBuf>,

    /// Per-file cyclomatic-complexity threshold for the code-scan reports (default: 25)
    #[arg(long, value_name = "N")]
    code_scan_complexity: Option<u32>,

    /// Open the generated HTML in the default browser
    #[arg(long)]
    open: bool,
}

// ── diff ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct DiffArgs {
    /// Baseline JSON result (the older scan)
    #[arg(value_name = "BASELINE_JSON")]
    baseline: PathBuf,

    /// Current JSON result (the newer scan)
    #[arg(value_name = "CURRENT_JSON")]
    current: PathBuf,

    /// Write delta JSON to this path
    #[arg(long, short = 'j', value_name = "PATH")]
    json_out: Option<PathBuf>,

    /// Write delta CSV to this path
    #[arg(long, short = 'c', value_name = "PATH")]
    csv_out: Option<PathBuf>,

    /// Write delta Excel (.xlsx) to this path
    #[arg(long, short = 'x', value_name = "PATH")]
    xlsx_out: Option<PathBuf>,

    /// Machine-readable key=value terminal output
    #[arg(long)]
    plain: bool,

    /// Suppress all output except errors
    #[arg(long, short = 'q')]
    quiet: bool,
}

// ── serve ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct ServeArgs {
    /// Load configuration from a TOML file
    #[arg(long)]
    config: Option<PathBuf>,
    /// Override the bind address (e.g. 0.0.0.0:4317)
    #[arg(long, value_name = "ADDR")]
    bind: Option<String>,
    /// Enable multi-user LAN mode: binds to 0.0.0.0, suppresses browser auto-open,
    /// disables desktop-only routes, and allows cross-origin API requests from LAN clients.
    /// Without this flag CORS restricts API access to localhost.
    #[arg(long)]
    server: bool,
}

// ── init ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct InitArgs {
    /// Where to write the config file (default: .oxide-sloc.toml in the current directory)
    #[arg(value_name = "PATH", default_value = ".oxide-sloc.toml")]
    output: PathBuf,

    /// Overwrite if the file already exists
    #[arg(long)]
    force: bool,
}

// ── validate ──────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct ValidateArgs {
    /// Path to the config file to validate (default: .oxide-sloc.toml)
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

// ── bundle ────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct BundleArgs {
    /// Path to the JSON analysis result produced by `analyze --json-out`
    #[arg(value_name = "RESULT_JSON")]
    input: PathBuf,

    /// Output directory that mirrors the local web UI's `out/web/` - the run
    /// directory and `registry.json` are created/updated under here
    #[arg(long, value_name = "DIR")]
    out_dir: PathBuf,

    /// Run identifier. Defaults to the run_id recorded in the JSON, else a new UUID.
    #[arg(long, value_name = "ID")]
    run_id: Option<String>,

    /// Project label for the run directory / registry entry. Defaults to the
    /// basename of the first input root, matching the web UI's derivation.
    #[arg(long, value_name = "LABEL")]
    label: Option<String>,
}

// ── send ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct SendArgs {
    /// Path to the JSON analysis result produced by `analyze --json-out`
    #[arg(value_name = "RESULT_JSON")]
    input: PathBuf,

    // --- SMTP ---
    /// Send report via email. Comma-separated recipient list.
    #[arg(long, value_name = "EMAIL,...")]
    smtp_to: Vec<String>,
    /// Sender address (From:). Required when --smtp-to is set.
    #[arg(long, value_name = "EMAIL")]
    smtp_from: Option<String>,
    /// SMTP host. Defaults to `SLOC_SMTP_HOST` env var.
    #[arg(long, value_name = "HOST", env = "SLOC_SMTP_HOST")]
    smtp_host: Option<String>,
    /// SMTP port (default 587).
    #[arg(long, value_name = "PORT", default_value = "587")]
    smtp_port: u16,
    /// SMTP username. Defaults to `SLOC_SMTP_USER` env var.
    #[arg(long, value_name = "USER", env = "SLOC_SMTP_USER")]
    smtp_user: Option<String>,
    /// SMTP password. Defaults to `SLOC_SMTP_PASS` env var.
    #[arg(long, value_name = "PASS", env = "SLOC_SMTP_PASS")]
    smtp_pass: Option<String>,

    // --- Webhook ---
    /// POST the JSON result to this URL (repeatable).
    #[arg(long, value_name = "URL")]
    webhook_url: Vec<String>,
    /// Bearer token for webhook auth. Defaults to `SLOC_WEBHOOK_TOKEN` env var.
    #[arg(long, value_name = "TOKEN", env = "SLOC_WEBHOOK_TOKEN")]
    webhook_token: Option<String>,
    /// Allow HTTP scheme and private/RFC-1918 IP addresses for webhook delivery.
    /// Also settable via `SLOC_ALLOW_PRIVATE_WEBHOOK=1`.
    /// Use in lab or corporate-intranet environments where the receiver is not publicly reachable.
    #[arg(long, env = "SLOC_ALLOW_PRIVATE_WEBHOOK")]
    allow_private_net: bool,

    // --- Microsoft Teams ---
    /// Post an Adaptive Card summary to a Microsoft Teams Incoming Webhook URL (repeatable).
    /// Obtain the URL from Teams: channel → Connectors → Incoming Webhook.
    #[arg(long, value_name = "URL")]
    notify_teams: Vec<String>,
    /// Optional URL linking to the full HTML report, included in the Teams card.
    #[arg(long, value_name = "URL")]
    report_url: Option<String>,

    // --- Atlassian Confluence ---
    /// Confluence base URL (e.g. <https://myco.atlassian.net> or <https://confluence.corp.com>).
    /// Defaults to `SLOC_CONFLUENCE_URL` env var.
    #[arg(long, value_name = "URL", env = "SLOC_CONFLUENCE_URL")]
    confluence_url: Option<String>,
    /// Atlassian account email (Cloud) or username (Server).
    /// Defaults to `SLOC_CONFLUENCE_USER` env var.
    #[arg(long, value_name = "USER", env = "SLOC_CONFLUENCE_USER")]
    confluence_username: Option<String>,
    /// API token (Cloud) or password/PAT (Server).
    /// Prefer the `SLOC_CONFLUENCE_TOKEN` env var to avoid credential exposure in process listings.
    #[arg(long, value_name = "TOKEN", env = "SLOC_CONFLUENCE_TOKEN")]
    confluence_token: Option<String>,
    /// Target Confluence space key (e.g. ENG). Defaults to `SLOC_CONFLUENCE_SPACE` env var.
    #[arg(long, value_name = "KEY", env = "SLOC_CONFLUENCE_SPACE")]
    confluence_space: Option<String>,
    /// Optional numeric parent page ID to nest the created page under.
    #[arg(long, value_name = "ID")]
    confluence_parent_id: Option<String>,
    /// Title of the Confluence page to create or update.
    #[arg(long, value_name = "TITLE")]
    confluence_page_title: Option<String>,
    /// URL linking to the full oxide-sloc HTML report, embedded in the Confluence page body.
    /// Defaults to --report-url if set.
    #[arg(long, value_name = "URL")]
    confluence_report_url: Option<String>,
}

// ── pr-comment ────────────────────────────────────────────────────────────────

/// Which VCS hosting the pull request lives on.
#[derive(Debug, Clone, clap::ValueEnum)]
enum VcsProvider {
    #[value(name = "github")]
    GitHub,
    #[value(name = "gitlab")]
    GitLab,
    #[value(name = "bitbucket")]
    Bitbucket,
    #[value(name = "azure")]
    AzureDevOps,
    #[value(name = "gitea")]
    Gitea,
}

#[derive(Debug, Args)]
struct PrCommentArgs {
    /// Path to the current scan JSON (the PR head).
    #[arg(value_name = "CURRENT_JSON")]
    current: PathBuf,

    /// Path to the baseline scan JSON (the target branch). Optional - if omitted,
    /// the comment shows absolute counts without a delta section.
    #[arg(long, value_name = "BASELINE_JSON")]
    baseline: Option<PathBuf>,

    /// VCS provider.
    #[arg(long, value_enum, default_value = "github")]
    provider: VcsProvider,

    /// API base URL. Defaults to `https://api.github.com` (GitHub),
    /// `https://gitlab.com` (GitLab), or `https://api.bitbucket.org` (Bitbucket).
    /// Required for Gitea (self-hosted, e.g. `https://gitea.example.com`) and
    /// Azure DevOps (the org base, e.g. `https://dev.azure.com/myorg`).
    /// Override for self-hosted / Server-Data-Center instances.
    #[arg(long, value_name = "URL", env = "SLOC_VCS_API_URL")]
    api_url: Option<String>,

    /// Repository. `owner/repo` (GitHub / Gitea), numeric project ID or
    /// `namespace/project` (GitLab), repo slug (Bitbucket Cloud, with --workspace),
    /// `PROJECT/repo` (Bitbucket Server/DC), or `project/repo` (Azure DevOps).
    #[arg(long, value_name = "REPO", env = "SLOC_VCS_REPO")]
    repo: String,

    /// Pull request / merge request number.
    #[arg(long, value_name = "NUMBER", env = "SLOC_PR_NUMBER")]
    pr_number: u64,

    /// API token with `repo` (GitHub), `api` (GitLab), or PR-write (Bitbucket) scope.
    /// Defaults to `SLOC_VCS_TOKEN` env var.
    #[arg(long, value_name = "TOKEN", env = "SLOC_VCS_TOKEN")]
    token: String,

    /// Bitbucket Cloud workspace (ignored by GitHub/GitLab and Bitbucket Server/DC).
    #[arg(long, value_name = "WORKSPACE", env = "SLOC_BB_WORKSPACE")]
    workspace: Option<String>,

    /// Bitbucket username for HTTP Basic (Cloud app passwords). Omit to use a
    /// Bearer access token / Server PAT. Ignored by GitHub/GitLab.
    #[arg(long, value_name = "USER", env = "SLOC_BB_USER")]
    bitbucket_user: Option<String>,

    /// Allow HTTP scheme and private/RFC-1918 addresses (self-hosted / on-prem hosts).
    /// Also settable via `SLOC_ALLOW_PRIVATE_WEBHOOK=1`.
    #[arg(long, env = "SLOC_ALLOW_PRIVATE_WEBHOOK")]
    allow_private_net: bool,

    /// Optional URL linking to the full HTML report, appended to the comment.
    #[arg(long, value_name = "URL")]
    report_url: Option<String>,
}

// ── jira ──────────────────────────────────────────────────────────────────────

/// How the SLOC summary is attached to the target Jira issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum JiraMode {
    /// Add a comment rendering the SLOC summary on the issue.
    #[value(name = "comment")]
    Comment,
    /// Attach a "remote link" pointing at the full HTML report.
    #[value(name = "remote-link")]
    RemoteLink,
    /// Write a headline metric into a custom field (requires --field-id).
    #[value(name = "field")]
    Field,
}

#[derive(Debug, Args)]
struct JiraArgs {
    /// Path to the current scan JSON produced by `analyze --json-out`.
    #[arg(value_name = "RESULT_JSON")]
    current: PathBuf,

    /// Optional baseline scan JSON. When set, a delta section is added to the comment.
    #[arg(long, value_name = "BASELINE_JSON")]
    baseline: Option<PathBuf>,

    /// Jira base URL (e.g. <https://jira.corp.com> or <https://myco.atlassian.net>).
    /// Defaults to `SLOC_JIRA_URL` env var.
    #[arg(long, value_name = "URL", env = "SLOC_JIRA_URL")]
    jira_url: Option<String>,

    /// Jira account email (Cloud) or username (Server). Omit to use a Bearer PAT.
    /// Defaults to `SLOC_JIRA_USER` env var.
    #[arg(long, value_name = "USER", env = "SLOC_JIRA_USER")]
    jira_username: Option<String>,

    /// API token (Cloud) or personal access token / password (Server).
    /// Prefer the `SLOC_JIRA_TOKEN` env var to avoid credential exposure in process listings.
    #[arg(long, value_name = "TOKEN", env = "SLOC_JIRA_TOKEN")]
    jira_token: Option<String>,

    /// Target issue key (e.g. ENG-1234). Defaults to `SLOC_JIRA_ISSUE` env var.
    #[arg(long, value_name = "KEY", env = "SLOC_JIRA_ISSUE")]
    issue_key: Option<String>,

    /// How to attach the summary to the issue.
    #[arg(long, value_enum, default_value = "comment")]
    mode: JiraMode,

    /// Custom field id to write when --mode field (e.g. customfield_10050).
    #[arg(long, value_name = "ID")]
    field_id: Option<String>,

    /// URL linking to the full HTML report (embedded in the comment / used as the
    /// remote-link href).
    #[arg(long, value_name = "URL")]
    report_url: Option<String>,

    /// Allow HTTP scheme and private/RFC-1918 addresses (on-prem Jira hosts).
    /// Also settable via `SLOC_ALLOW_PRIVATE_WEBHOOK=1`.
    #[arg(long, env = "SLOC_ALLOW_PRIVATE_WEBHOOK")]
    allow_private_net: bool,

    /// Print the HTTP method, URL, and redacted body without making a network call.
    #[arg(long)]
    dry_run: bool,
}

// ── bitbucket-status ────────────────────────────────────────────────────────--

/// Build outcome reported to Bitbucket for a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum BuildState {
    #[value(name = "SUCCESSFUL", alias = "successful")]
    Successful,
    #[value(name = "FAILED", alias = "failed")]
    Failed,
    #[value(name = "INPROGRESS", alias = "inprogress")]
    InProgress,
}

impl BuildState {
    /// Bitbucket's `state` token. Cloud and Server/DC share the same vocabulary.
    fn as_token(self) -> &'static str {
        match self {
            BuildState::Successful => "SUCCESSFUL",
            BuildState::Failed => "FAILED",
            BuildState::InProgress => "INPROGRESS",
        }
    }
}

#[derive(Debug, Args)]
struct BitbucketStatusArgs {
    /// Path to the current scan JSON produced by `analyze --json-out`.
    #[arg(value_name = "RESULT_JSON")]
    current: PathBuf,

    /// Build state to report.
    #[arg(long, value_enum, default_value = "SUCCESSFUL")]
    state: BuildState,

    /// Bitbucket base URL. Defaults to `https://api.bitbucket.org` (Cloud) or
    /// `SLOC_BB_URL` env var. Point at your Server/DC host for on-prem.
    #[arg(long, value_name = "URL", env = "SLOC_BB_URL")]
    bitbucket_url: Option<String>,

    /// Bitbucket Cloud workspace (Cloud only; ignored on Server/DC).
    #[arg(long, value_name = "WORKSPACE", env = "SLOC_BB_WORKSPACE")]
    workspace: Option<String>,

    /// Repository: repo slug (Cloud, with --workspace) or `PROJECT/repo` (Server/DC).
    #[arg(long, value_name = "REPO", env = "SLOC_BB_REPO")]
    repo: String,

    /// Commit SHA to attach the build status to. Defaults to `SLOC_BB_COMMIT` env var.
    #[arg(long, value_name = "SHA", env = "SLOC_BB_COMMIT")]
    commit: Option<String>,

    /// Bitbucket username for HTTP Basic (Cloud app passwords). Omit to use a
    /// Bearer access token / Server PAT.
    #[arg(long, value_name = "USER", env = "SLOC_BB_USER")]
    bitbucket_user: Option<String>,

    /// API token / app password / PAT. Defaults to `SLOC_BB_TOKEN` env var.
    #[arg(long, value_name = "TOKEN", env = "SLOC_BB_TOKEN")]
    token: Option<String>,

    /// Status key (stable identifier for this check). Default: `oxide-sloc`.
    #[arg(long, value_name = "KEY", default_value = "oxide-sloc")]
    key: String,

    /// URL linking to the full HTML report (the build-status target URL).
    #[arg(long, value_name = "URL")]
    report_url: Option<String>,

    /// Allow HTTP scheme and private/RFC-1918 addresses (on-prem Bitbucket hosts).
    /// Also settable via `SLOC_ALLOW_PRIVATE_WEBHOOK=1`.
    #[arg(long, env = "SLOC_ALLOW_PRIVATE_WEBHOOK")]
    allow_private_net: bool,

    /// Print the HTTP method, URL, and redacted body without making a network call.
    #[arg(long)]
    dry_run: bool,
}

// ── git-scan ──────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct GitScanArgs {
    /// Repository URL or local path
    #[arg(value_name = "REPO")]
    repo: String,

    /// Branch, tag, or commit SHA to scan (default: HEAD / default branch)
    #[arg(long, default_value = "HEAD", value_name = "REF")]
    git_ref: String,

    /// Directory to cache cloned repositories
    #[arg(long, value_name = "DIR")]
    clones_dir: Option<PathBuf>,

    /// Allow offline import from a git bundle, file:// mirror, or local path
    /// (sets SLOC_GIT_ALLOW_LOCAL; requires --local-root or SLOC_GIT_LOCAL_ROOT)
    #[arg(long)]
    allow_local: bool,

    /// Directory local/offline sources must resolve under (sets SLOC_GIT_LOCAL_ROOT)
    #[arg(long, value_name = "DIR")]
    local_root: Option<PathBuf>,

    /// Write JSON result to this path
    #[arg(long, short = 'j', value_name = "PATH")]
    json_out: Option<PathBuf>,

    /// Write HTML report to this path
    #[arg(long, short = 'H', value_name = "PATH")]
    html_out: Option<PathBuf>,

    /// Write CSV summary to this path
    #[arg(long, short = 'c', value_name = "PATH")]
    csv_out: Option<PathBuf>,

    /// Machine-readable key=value terminal output
    #[arg(long)]
    plain: bool,

    /// Suppress all output except errors
    #[arg(long, short = 'q')]
    quiet: bool,
}

// ── git-compare ───────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct GitCompareArgs {
    /// Repository URL or local path
    #[arg(value_name = "REPO")]
    repo: String,

    /// Baseline (older) ref - branch, tag, or commit SHA
    #[arg(value_name = "BASELINE_REF")]
    baseline_ref: String,

    /// Current (newer) ref - branch, tag, or commit SHA
    #[arg(value_name = "CURRENT_REF")]
    current_ref: String,

    /// Directory to cache cloned repositories
    #[arg(long, value_name = "DIR")]
    clones_dir: Option<PathBuf>,

    /// Allow offline import from a git bundle, file:// mirror, or local path
    /// (sets SLOC_GIT_ALLOW_LOCAL; requires --local-root or SLOC_GIT_LOCAL_ROOT)
    #[arg(long)]
    allow_local: bool,

    /// Directory local/offline sources must resolve under (sets SLOC_GIT_LOCAL_ROOT)
    #[arg(long, value_name = "DIR")]
    local_root: Option<PathBuf>,

    /// Write delta JSON to this path
    #[arg(long, short = 'j', value_name = "PATH")]
    json_out: Option<PathBuf>,

    /// Write delta CSV to this path
    #[arg(long, short = 'c', value_name = "PATH")]
    csv_out: Option<PathBuf>,

    /// Machine-readable key=value terminal output
    #[arg(long)]
    plain: bool,

    /// Suppress all output except errors
    #[arg(long, short = 'q')]
    quiet: bool,
}

// ── watch ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
struct WatchArgs {
    /// Repository URL or local path to monitor
    #[arg(value_name = "REPO")]
    repo: String,

    /// Branch to watch for new commits
    #[arg(long, default_value = "main", value_name = "BRANCH")]
    branch: String,

    /// Poll interval in seconds (minimum 60)
    #[arg(long, default_value = "300", value_name = "SECS")]
    interval: u64,

    /// Directory to cache cloned repositories
    #[arg(long, value_name = "DIR")]
    clones_dir: Option<PathBuf>,

    /// Allow offline import from a git bundle, file:// mirror, or local path
    /// (sets SLOC_GIT_ALLOW_LOCAL; requires --local-root or SLOC_GIT_LOCAL_ROOT)
    #[arg(long)]
    allow_local: bool,

    /// Directory local/offline sources must resolve under (sets SLOC_GIT_LOCAL_ROOT)
    #[arg(long, value_name = "DIR")]
    local_root: Option<PathBuf>,

    /// Write each scan's JSON result to this directory
    #[arg(long, value_name = "DIR")]
    output_dir: Option<PathBuf>,

    /// Suppress non-error output
    #[arg(long, short = 'q')]
    quiet: bool,
}

// ── prune ───────────────────────────────────────────────────────────────────────

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Args)]
struct PruneArgs {
    /// Delete scan runs older than this many days
    #[arg(long, value_name = "DAYS")]
    older_than: Option<u32>,

    /// Keep only the N most recent scan runs; delete the rest
    #[arg(long, value_name = "N")]
    keep_last: Option<u32>,

    /// Output tree to prune (defaults to the same location the web server uses:
    /// `$OXIDE_SLOC_ROOT/out/web`, or `./out/web`)
    #[arg(long, value_name = "DIR")]
    output_dir: Option<PathBuf>,

    /// Also rotate/remove the audit log (`$SLOC_AUDIT_LOG`) and its rotated history
    #[arg(long)]
    logs: bool,

    /// Actually delete. Without this flag prune only reports what it *would* remove.
    #[arg(long, short = 'y')]
    yes: bool,

    /// Emit a machine-readable JSON summary instead of human text
    #[arg(long)]
    json: bool,
}

// ── entry point ───────────────────────────────────────────────────────────────

/// Resolve the effective command from the parsed top-level args.
///
/// Dispatch rules (preserving the documented "bare command starts the web UI" contract):
/// - an explicit subcommand always wins;
/// - no subcommand **with** a positional path (`oxide-sloc .`, `oxide-sloc src tests`) is a
///   shorthand for `analyze <paths>`, so the obvious first command prints a per-language table
///   like `tokei`/`scc` instead of launching a server;
/// - no subcommand and no path (`oxide-sloc`) starts `serve`, as before (also the Docker default).
fn resolve_command(command: Option<Commands>, paths: Vec<PathBuf>) -> Commands {
    match command {
        Some(cmd) => cmd,
        None if !paths.is_empty() => Commands::Analyze(Box::new(AnalyzeArgs {
            paths,
            ..Default::default()
        })),
        None => Commands::Serve(ServeArgs {
            config: None,
            bind: None,
            server: false,
        }),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Use the ring crypto provider deliberately: the aws-lc-rs default pulls in cmake +
    // a C toolchain, which breaks the air-gapped/offline and Windows builds. PQ key
    // exchange (the reason ring's default_provider is deprecated) is not required here.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                EnvFilter::new("warn,headless_chrome::browser::transport=error")
            }),
        )
        .init();

    let cli = Cli::parse();

    match resolve_command(cli.command, cli.paths) {
        Commands::Analyze(args) => run_analyze(*args).await,
        Commands::Batch(args) => run_batch(args).await,
        Commands::Report(args) => run_report(&args),
        Commands::Diff(args) => run_diff(&args),
        Commands::Serve(args) => run_serve(args).await,
        Commands::Init(args) => run_init(&args),
        Commands::Validate(args) => run_validate(&args),
        Commands::Send(args) => run_send(*args).await,
        Commands::Bundle(args) => run_bundle(&args),
        Commands::GitScan(args) => run_git_scan(args).await,
        Commands::GitCompare(args) => run_git_compare(args),
        Commands::Watch(args) => run_watch(args).await,
        Commands::Prune(args) => run_prune(&args),
        Commands::VerifyAudit(args) => run_verify_audit(&args),
        Commands::PrComment(args) => run_pr_comment(args).await,
        Commands::Jira(args) => run_jira(args).await,
        Commands::BitbucketStatus(args) => run_bitbucket_status(args).await,
        Commands::Healthz(args) => run_healthz(args).await,
        Commands::Completions { shell } => {
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "oxide-sloc",
                &mut std::io::stdout(),
            );
            Ok(())
        }
    }
}

// ── verify-audit handler ──────────────────────────────────────────────────────

/// Resolve the default health-probe URL from `SLOC_BIND` (falling back to the
/// default bind), normalising a wildcard host to loopback so the probe connects.
fn default_healthz_url() -> String {
    let bind = std::env::var("SLOC_BIND").unwrap_or_else(|_| "127.0.0.1:4317".to_string());
    let host_port = bind
        .replace("0.0.0.0", "127.0.0.1")
        .replace("[::]", "[::1]");
    format!("http://{host_port}/healthz")
}

/// Probe the server's `/healthz` endpoint. Prints a one-line status and exits 0
/// when healthy; exits 1 (via a non-zero process code) when unreachable or the
/// endpoint returns a non-2xx status. Used by Docker's HEALTHCHECK.
async fn run_healthz(args: HealthzArgs) -> Result<()> {
    let url = args.url.unwrap_or_else(default_healthz_url);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(args.timeout))
        .build()
        .context("failed to build HTTP client")?;
    match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            println!("healthy: {url} -> {}", resp.status());
            Ok(())
        }
        Ok(resp) => {
            eprintln!("unhealthy: {url} -> {}", resp.status());
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("unhealthy: {url} -> {e}");
            std::process::exit(1);
        }
    }
}

fn run_verify_audit(args: &VerifyAuditArgs) -> Result<()> {
    let log = args
        .log
        .clone()
        .or_else(|| std::env::var_os("SLOC_AUDIT_LOG").map(PathBuf::from))
        .context("no audit log path given; pass one as an argument or set SLOC_AUDIT_LOG")?;
    let key = args
        .key
        .clone()
        .or_else(|| std::env::var("SLOC_AUDIT_HMAC_KEY").ok())
        .filter(|s| !s.is_empty())
        .context(
            "no integrity key given; pass --key or set SLOC_AUDIT_HMAC_KEY (the same \
             value used when the log was written)",
        )?;

    let report = sloc_web::verify_audit_file(&log, &key);
    if report.ok {
        println!(
            "OK: {} record(s) verified - chain intact ({})",
            report.records,
            log.display()
        );
        Ok(())
    } else {
        let detail = report.detail.as_deref().unwrap_or("verification failed");
        match report.first_bad_line {
            Some(line) => eprintln!(
                "FAIL: {} ({}:{}) after {} record(s)",
                detail,
                log.display(),
                line,
                report.records.saturating_sub(1)
            ),
            None => eprintln!("FAIL: {} ({})", detail, log.display()),
        }
        // Non-zero exit so CI / SIEM tooling can gate on tamper detection.
        std::process::exit(2);
    }
}

// ── analyze handler ───────────────────────────────────────────────────────────

fn log_written(path: &Path, quiet: bool) {
    if !quiet {
        eprintln!("wrote {}", path.display());
    }
}

/// Expand the `--all-formats` convenience into the six canonical web-UI
/// artifact paths under `--out-dir`, mirroring the bundle a GUI run writes
/// (`RunArtifacts`: json, html, pdf, csv, xlsx, scan-config). Any format whose
/// explicit `--*-out` flag was already given is left untouched, so an explicit
/// path always wins. No-op when `--all-formats` is not set. Clap's `requires`
/// guarantees `--out-dir` is present whenever `--all-formats` is, so a missing
/// directory here is treated as a no-op rather than an error.
fn expand_all_formats(args: &mut AnalyzeArgs) -> Result<()> {
    if !args.all_formats {
        return Ok(());
    }
    let Some(dir) = args.out_dir.clone() else {
        return Ok(());
    };
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating output dir {}", dir.display()))?;
    args.json_out.get_or_insert_with(|| dir.join("result.json"));
    args.html_out.get_or_insert_with(|| dir.join("report.html"));
    args.pdf_out.get_or_insert_with(|| dir.join("report.pdf"));
    args.csv_out.get_or_insert_with(|| dir.join("report.csv"));
    args.xlsx_out.get_or_insert_with(|| dir.join("report.xlsx"));
    args.scan_config_out
        .get_or_insert_with(|| dir.join("scan-config.json"));
    Ok(())
}

/// When `--open` is passed with no explicit output target, default to writing the
/// full artifact bundle into `~/Desktop/oxide-sloc-reports/<project>-<timestamp>/`
/// so results land somewhere predictable and openable rather than inside the repo
/// (where a relative `out/…` path would otherwise resolve). A no-op when `--open`
/// is absent or any output flag was already given - an explicit target always wins.
fn apply_default_open_location(args: &mut AnalyzeArgs) {
    if !args.open {
        return;
    }
    if args.all_formats
        || args.out_dir.is_some()
        || args.json_out.is_some()
        || args.html_out.is_some()
        || args.pdf_out.is_some()
        || args.csv_out.is_some()
        || args.xlsx_out.is_some()
    {
        return;
    }
    let project = args
        .paths
        .first()
        .and_then(|p| derive_project_name(p))
        .unwrap_or_else(|| "scan".to_string());
    let stamp = chrono::Local::now().format("%Y-%m-%d-%H%M%S");
    let dir = desktop_dir()
        .join("oxide-sloc-reports")
        .join(format!("{project}-{stamp}"));
    args.out_dir = Some(dir);
    args.all_formats = true;
}

/// Resolve the current user's Desktop directory. Uses `%USERPROFILE%` on Windows
/// (falling back to the OneDrive-redirected Desktop common on Windows 11) and
/// `$HOME` elsewhere; defaults to the current directory if neither is set.
fn desktop_dir() -> PathBuf {
    let profile = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let primary = profile.join("Desktop");
    if primary.is_dir() {
        return primary;
    }
    let onedrive = profile.join("OneDrive").join("Desktop");
    if onedrive.is_dir() {
        return onedrive;
    }
    primary
}

/// Derive a filesystem-safe project name from a scanned path (its final
/// component), stripping characters that are invalid in Windows paths.
fn derive_project_name(path: &Path) -> Option<String> {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let name: String = abs
        .file_name()?
        .to_string_lossy()
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) { '-' } else { c })
        .collect();
    let trimmed = name.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Write the complete standalone CI bundle into `--out-dir` and print the entry pages.
fn write_ci_bundle_outputs(run: &AnalysisRun, args: &AnalyzeArgs, quiet: bool) -> Result<()> {
    let Some(dir) = args.out_dir.as_deref() else {
        anyhow::bail!("--ci-bundle requires --out-dir");
    };
    let paths = sloc_report::write_ci_bundle(run, dir)?;
    if !quiet {
        println!("ci-bundle written to {}", paths.dir.display());
        println!("  dashboard : {}", paths.dashboard_html.display());
        println!("  report    : {}", paths.report_html.display());
        println!("  summary   : {}", paths.summary_json.display());
    }
    Ok(())
}

/// Write all requested output artifacts and print paths when not quiet.
fn write_outputs(run: &AnalysisRun, args: &AnalyzeArgs, quiet: bool) -> Result<()> {
    if let Some(path) = &args.json_out {
        write_json(run, path)?;
        log_written(path, quiet);
    }

    if let Some(path) = &args.html_out {
        // Embed a relative link to the PDF when both outputs land in the same
        // directory - lets "View PDF" open the pre-generated file from Jenkins
        // HTML Publisher (or any static host) without a live oxide-sloc server.
        write_html_with_pdf_link(run, path, args.pdf_out.as_deref())?;
        log_written(path, quiet);
    }

    if let Some(path) = &args.pdf_out {
        write_pdf_from_run(run, path)?;
        log_written(path, quiet);
    }

    if let Some(path) = &args.csv_out {
        write_csv(run, path)?;
        log_written(path, quiet);
    }

    if let Some(path) = &args.xlsx_out {
        write_xlsx(run, path)?;
        log_written(path, quiet);
    }

    let code_scan = CodeScanOptions {
        complexity_threshold: args
            .code_scan_complexity
            .or(args.max_complexity)
            .unwrap_or(sloc_report::DEFAULT_COMPLEXITY_THRESHOLD),
    };

    if let Some(path) = &args.sarif_out {
        write_sarif(run, path, code_scan)?;
        log_written(path, quiet);
    }

    if let Some(path) = &args.codeclimate_out {
        write_codeclimate(run, path, code_scan)?;
        log_written(path, quiet);
    }

    if let Some(path) = &args.bitbucket_out {
        write_bitbucket(run, path, code_scan)?;
        log_written(path, quiet);
    }

    if let Some(path) = &args.cloc_out {
        write_cloc_json(run, path)?;
        log_written(path, quiet);
    }

    if let Some(path) = &args.scan_config_out {
        write_scan_config(run, path, args)?;
        log_written(path, quiet);
    }

    if let Some(dir) = &args.sub_html_out_dir {
        write_sub_html_reports(run, dir, quiet)?;
    }

    Ok(())
}

fn write_scan_config(run: &AnalysisRun, path: &Path, args: &AnalyzeArgs) -> Result<()> {
    let policy_str = serde_json::to_value(run.effective_configuration.analysis.mixed_line_policy)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "code_only".to_string());
    let behavior_str =
        serde_json::to_value(run.effective_configuration.analysis.binary_file_behavior)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_else(|| "skip".to_string());

    let json = serde_json::to_string_pretty(&serde_json::json!({
        "oxide_sloc_version": env!("CARGO_PKG_VERSION"),
        "path": run.input_roots.first().cloned().unwrap_or_default(),
        "include_globs": run.effective_configuration.discovery.include_globs.join("\n"),
        "exclude_globs": run.effective_configuration.discovery.exclude_globs.join("\n"),
        "submodule_breakdown": run.effective_configuration.discovery.submodule_breakdown,
        "mixed_line_policy": policy_str,
        "python_docstrings_as_comments":
            run.effective_configuration.analysis.python_docstrings_as_comments,
        "generated_file_detection":
            run.effective_configuration.analysis.generated_file_detection,
        "minified_file_detection":
            run.effective_configuration.analysis.minified_file_detection,
        "vendor_directory_detection":
            run.effective_configuration.analysis.vendor_directory_detection,
        "include_lockfiles": run.effective_configuration.analysis.include_lockfiles,
        "binary_file_behavior": behavior_str,
        "output_dir": path.parent().and_then(|p| p.to_str()).unwrap_or(""),
        "report_title": run.effective_configuration.reporting.report_title,
        "generate_html": args.html_out.is_some(),
        "generate_pdf": args.pdf_out.is_some(),
    }))
    .context("scan-config serialization failed")?;
    std::fs::write(path, json).with_context(|| format!("writing scan-config to {}", path.display()))
}

fn write_sub_html_reports(run: &AnalysisRun, dir: &Path, quiet: bool) -> Result<()> {
    if run.submodule_summaries.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating sub-html dir {}", dir.display()))?;
    let parent_path = run.input_roots.first().map_or("", String::as_str);
    for sub in &run.submodule_summaries {
        let safe = sloc_web::sanitize_project_label(&sub.name);
        let sub_run = sloc_web::build_sub_run(run, sub, parent_path);
        let html = sloc_report::render_sub_report_html(&sub_run, None)
            .with_context(|| format!("rendering sub-report for '{}'", sub.name))?;
        let out_path = dir.join(format!("sub_{safe}.html"));
        std::fs::write(&out_path, html.as_bytes())
            .with_context(|| format!("writing sub-report to {}", out_path.display()))?;
        log_written(&out_path, quiet);
    }
    Ok(())
}

/// Check threshold and warning-count exit conditions after outputs are written.
fn check_exit_conditions(
    run: &AnalysisRun,
    fail_on_warnings: bool,
    fail_below: Option<u64>,
    fail_on_budget: bool,
) {
    if fail_on_warnings && !run.warnings.is_empty() {
        eprintln!(
            "error: {} warning(s) found - failing due to --fail-on-warnings",
            run.warnings.len()
        );
        std::process::exit(2);
    }

    if let Some(threshold) = fail_below
        && run.summary_totals.code_lines < threshold
    {
        eprintln!(
            "error: code lines ({}) below threshold {} (--fail-below)",
            run.summary_totals.code_lines, threshold
        );
        std::process::exit(3);
    }

    if fail_on_budget && let Some(budget) = &run.effective_configuration.analysis.budget {
        check_budget(run, budget);
    }
}

// Multiple conditions (total and per-language) each set `violated`; an if-let-seq refactor
// would be less clear here since both conditions need to print their own error messages.
#[allow(clippy::useless_let_if_seq)]
fn check_budget(run: &AnalysisRun, budget: &sloc_config::BudgetConfig) {
    let mut violated = false;

    if budget.total_max > 0 && run.summary_totals.code_lines > budget.total_max {
        eprintln!(
            "error: budget exceeded - total code lines {} > limit {} (--fail-on-budget)",
            run.summary_totals.code_lines, budget.total_max
        );
        violated = true;
    }

    for lang_row in &run.totals_by_language {
        let key = lang_row.language.display_name().to_ascii_lowercase();
        if let Some(&limit) = budget.per_language.get(&key)
            && lang_row.code_lines > limit
        {
            eprintln!(
                "error: budget exceeded - {} code lines {} > limit {} (--fail-on-budget)",
                lang_row.language.display_name(),
                lang_row.code_lines,
                limit
            );
            violated = true;
        }
    }

    if violated {
        std::process::exit(4);
    }
}

fn apply_complexity_gate(run: &AnalysisRun, max_cc: u32) {
    let violators: Vec<_> = run
        .per_file_records
        .iter()
        .filter(|f| f.cyclomatic_complexity.is_some_and(|cc| cc > max_cc))
        .collect();
    if !violators.is_empty() {
        eprintln!(
            "error: {} file(s) exceed --max-complexity {} (exit 6)",
            violators.len(),
            max_cc
        );
        for f in violators.iter().take(10) {
            eprintln!(
                "  {} complexity={}",
                f.relative_path,
                f.cyclomatic_complexity.unwrap_or(0)
            );
        }
        std::process::exit(6);
    }
}

async fn run_analyze(mut args: AnalyzeArgs) -> Result<()> {
    apply_default_open_location(&mut args);
    // --ci-bundle writes the whole standalone directory itself; don't also expand the six
    // --all-formats paths (that would double-write report.html et al. at the top level).
    if !args.ci_bundle {
        expand_all_formats(&mut args)?;
    }
    let config = resolve_analyze_config(&args)?;
    let quiet = args.quiet;
    let mut run = tokio::task::spawn_blocking(move || analyze(&config, "analyze", None, None))
        .await
        .context("analysis task failed to join")??;

    // Allow explicit CI override of the git branch when auto-detection yields
    // nothing (e.g. detached HEAD checkouts in Jenkins with no env vars set).
    if let Some(ref branch) = args.git_branch
        && !branch.is_empty()
    {
        run.git_branch = Some(branch.clone());
    }

    if !quiet {
        print_summary(&run, args.per_file, args.plain);
    }

    if args.ci_bundle {
        write_ci_bundle_outputs(&run, &args, quiet)?;
    } else {
        write_outputs(&run, &args, quiet)?;
    }

    if args.open {
        open_outputs(&args, quiet);
    }

    // Save baseline snapshot if requested.
    if let Some(name) = &args.set_baseline {
        let baselines_path = resolve_baselines_path();
        let mut store = BaselineStore::load(&baselines_path);
        store.set(BaselineEntry {
            name: name.clone(),
            saved_at: chrono::Utc::now(),
            run_id: run.tool.run_id.clone(),
            summary: sloc_core::ScanSummarySnapshot::from(&run.summary_totals),
            json_path: args.json_out.clone(),
        });
        store.save(&baselines_path)?;
        if !quiet {
            eprintln!("baseline '{}' saved → {}", name, baselines_path.display());
        }
    }

    // Threshold / warning exit codes (checked after all outputs are written)
    check_exit_conditions(
        &run,
        args.fail_on_warnings,
        args.fail_below,
        args.fail_on_budget,
    );

    // Cyclomatic complexity gate: exit 6 if any file exceeds the threshold.
    if let Some(max_cc) = args.max_complexity {
        apply_complexity_gate(&run, max_cc);
    }

    // Baseline growth check.
    if let Some(baseline_name) = &args.fail_above_baseline {
        let baselines_path = resolve_baselines_path();
        let store = BaselineStore::load(&baselines_path);
        let result = check_against_baseline(
            &store,
            baseline_name,
            run.summary_totals.code_lines,
            args.max_delta_pct,
        )?;
        result.print_summary();
        if result.exceeded {
            std::process::exit(5);
        }
    }

    Ok(())
}

// ── batch handler ─────────────────────────────────────────────────────────────

/// Which per-project artifacts to write for each project in a batch.
#[derive(Debug, Clone, Copy)]
struct BatchFormats {
    json: bool,
    html: bool,
    csv: bool,
    xlsx: bool,
}

async fn run_batch(args: BatchArgs) -> Result<()> {
    let entries = parse_batch_manifest(&args.from, args.profile.as_deref())?;
    let out_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("out/batch"));
    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("creating batch output dir {}", out_dir.display()))?;

    // At least JSON is always produced so the index and any later re-render work.
    let fmt = BatchFormats {
        json: args.json || !(args.html || args.csv || args.xlsx),
        html: args.html,
        csv: args.csv,
        xlsx: args.xlsx,
    };

    let jobs = args.jobs.max(1);
    let total = entries.len();
    let quiet = args.quiet;
    if !quiet {
        eprintln!(
            "batch: scanning {total} project(s) into {} (jobs={jobs})",
            out_dir.display()
        );
    }

    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(jobs));
    let mut set = tokio::task::JoinSet::new();
    for (idx, entry) in entries.into_iter().enumerate() {
        let permit = std::sync::Arc::clone(&sem)
            .acquire_owned()
            .await
            .context("batch scheduler semaphore closed unexpectedly")?;
        let out_dir = out_dir.clone();
        set.spawn_blocking(move || {
            let _permit = permit;
            let item = scan_one_batch_entry(&entry, &out_dir, fmt);
            if !quiet {
                if item.ok {
                    eprintln!("  [ok]     {}", item.label);
                } else {
                    eprintln!(
                        "  [FAILED] {}: {}",
                        item.label,
                        item.error.as_deref().unwrap_or("error")
                    );
                }
            }
            (idx, item)
        });
    }

    let mut collected: Vec<(usize, BatchItemResult)> = Vec::with_capacity(total);
    while let Some(joined) = set.join_next().await {
        collected.push(joined.context("a batch scan task panicked")?);
    }
    collected.sort_by_key(|(idx, _)| *idx);
    let items: Vec<BatchItemResult> = collected.into_iter().map(|(_, item)| item).collect();

    let index = BatchIndex::new(env!("CARGO_PKG_VERSION"), items);

    let index_json = out_dir.join("batch-index.json");
    std::fs::write(&index_json, serde_json::to_string_pretty(&index)?)
        .with_context(|| format!("writing {}", index_json.display()))?;
    let index_html = out_dir.join("batch-index.html");
    std::fs::write(&index_html, render_batch_index_html(&index))
        .with_context(|| format!("writing {}", index_html.display()))?;

    if !quiet {
        eprintln!(
            "batch: {} ok, {} failed",
            index.ok_count(),
            index.fail_count()
        );
        eprintln!("wrote {}", index_json.display());
        eprintln!("wrote {}", index_html.display());
    }

    // Signal a non-zero exit when any project failed so CI can gate on it; the
    // index + per-project artifacts are already written above.
    if index.fail_count() > 0 {
        std::process::exit(7);
    }
    Ok(())
}

/// Scan a single batch entry and write its requested artifacts. Never panics;
/// any failure is captured into the returned [`BatchItemResult`].
fn scan_one_batch_entry(entry: &BatchEntry, out_dir: &Path, fmt: BatchFormats) -> BatchItemResult {
    let outcome = (|| -> Result<(ScanSummarySnapshot, Vec<String>)> {
        let mut config = load_base_config(entry.config.as_deref())?;
        config.discovery.root_paths = vec![entry.path.clone()];
        if let Some(profile) = &entry.profile {
            config.apply_profile(profile)?;
        }
        config.validate()?;
        let run = analyze(&config, "batch", None, None)?;

        let dir = out_dir.join(&entry.label);
        std::fs::create_dir_all(&dir)?;
        let mut artifacts = Vec::new();
        if fmt.json {
            write_json(&run, &dir.join("result.json"))?;
            artifacts.push(format!("{}/result.json", entry.label));
        }
        if fmt.html {
            write_html(&run, &dir.join("report.html"))?;
            artifacts.push(format!("{}/report.html", entry.label));
        }
        if fmt.csv {
            write_csv(&run, &dir.join("report.csv"))?;
            artifacts.push(format!("{}/report.csv", entry.label));
        }
        if fmt.xlsx {
            write_xlsx(&run, &dir.join("report.xlsx"))?;
            artifacts.push(format!("{}/report.xlsx", entry.label));
        }
        Ok((ScanSummarySnapshot::from(&run.summary_totals), artifacts))
    })();

    let (ok, error, summary, artifacts) = match outcome {
        Ok((summary, artifacts)) => (true, None, Some(summary), artifacts),
        Err(e) => (false, Some(e.to_string()), None, Vec::new()),
    };
    BatchItemResult {
        label: entry.label.clone(),
        path: entry.path.display().to_string(),
        profile: entry.profile.clone(),
        ok,
        error,
        summary,
        artifacts,
    }
}

// ── report handler ────────────────────────────────────────────────────────────

fn run_report(args: &ReportArgs) -> Result<()> {
    let run = read_json(&args.input)?;

    if args.html_out.is_none()
        && args.pdf_out.is_none()
        && args.csv_out.is_none()
        && args.xlsx_out.is_none()
        && args.sarif_out.is_none()
        && args.codeclimate_out.is_none()
        && args.bitbucket_out.is_none()
        && args.cloc_out.is_none()
    {
        anyhow::bail!(
            "provide at least one of --html-out, --pdf-out, --csv-out, --xlsx-out, \
             --sarif-out, --codeclimate-out, --bitbucket-out, --cloc-out"
        );
    }

    if let Some(path) = &args.html_out {
        write_html(&run, path)?;
        eprintln!("wrote {}", path.display());
        if args.open {
            open_default_app(path);
            reveal_in_file_manager(path);
        }
    }

    if let Some(path) = &args.pdf_out {
        write_pdf_from_run(&run, path)?;
        eprintln!("wrote {}", path.display());
    }

    if let Some(path) = &args.csv_out {
        write_csv(&run, path)?;
        eprintln!("wrote {}", path.display());
    }

    if let Some(path) = &args.xlsx_out {
        write_xlsx(&run, path)?;
        eprintln!("wrote {}", path.display());
    }

    let code_scan = CodeScanOptions {
        complexity_threshold: args
            .code_scan_complexity
            .unwrap_or(sloc_report::DEFAULT_COMPLEXITY_THRESHOLD),
    };

    if let Some(path) = &args.sarif_out {
        write_sarif(&run, path, code_scan)?;
        eprintln!("wrote {}", path.display());
    }

    if let Some(path) = &args.codeclimate_out {
        write_codeclimate(&run, path, code_scan)?;
        eprintln!("wrote {}", path.display());
    }

    if let Some(path) = &args.bitbucket_out {
        write_bitbucket(&run, path, code_scan)?;
        eprintln!("wrote {}", path.display());
    }

    if let Some(path) = &args.cloc_out {
        write_cloc_json(&run, path)?;
        eprintln!("wrote {}", path.display());
    }

    Ok(())
}

// ── bundle handler ────────────────────────────────────────────────────────────

fn run_bundle(args: &BundleArgs) -> Result<()> {
    let run = read_json(&args.input)
        .with_context(|| format!("failed to read result JSON: {}", args.input.display()))?;

    // Resolve the run id: explicit flag, else the run_id embedded in the JSON, else a
    // fresh UUID (uuid is already a CLI dependency - reuse it, no new dep).
    let run_id = args
        .run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                let embedded = run.tool.run_id.trim();
                if embedded.is_empty() {
                    uuid::Uuid::new_v4().simple().to_string()
                } else {
                    embedded.to_string()
                }
            },
            String::from,
        );

    let run_dir = sloc_web::bundle_run(&run, &args.out_dir, &run_id, args.label.as_deref())
        .context("failed to bundle run into local web-UI layout")?;

    // The created run directory is the actionable output - print it to stdout.
    println!("{}", run_dir.display());
    Ok(())
}

// ── diff handler ──────────────────────────────────────────────────────────────

fn run_diff(args: &DiffArgs) -> Result<()> {
    let baseline = read_json(&args.baseline)
        .with_context(|| format!("failed to read baseline: {}", args.baseline.display()))?;
    let current = read_json(&args.current)
        .with_context(|| format!("failed to read current: {}", args.current.display()))?;

    let comparison = compute_delta(&baseline, &current);

    if !args.quiet {
        print_diff_summary(&comparison, args.plain);
    }

    if let Some(path) = &args.json_out {
        let json = serde_json::to_string_pretty(&comparison)
            .context("failed to serialize diff to JSON")?;
        std::fs::write(path, json)
            .with_context(|| format!("failed to write {}", path.display()))?;
        eprintln!("wrote {}", path.display());
    }

    if let Some(path) = &args.csv_out {
        write_diff_csv(&comparison, path)?;
        eprintln!("wrote {}", path.display());
    }

    if let Some(path) = &args.xlsx_out {
        write_diff_xlsx(&comparison, path)?;
        eprintln!("wrote {}", path.display());
    }

    Ok(())
}

// ── serve handler ─────────────────────────────────────────────────────────────

async fn run_serve(args: ServeArgs) -> Result<()> {
    let mut config = load_base_config(args.config.as_deref())?;
    // SLOC_BIND overrides the config file but is itself overridden by --bind.
    let bind_env = std::env::var("SLOC_BIND").ok().filter(|s| !s.is_empty());
    if args.server {
        config.web.server_mode = true;
        if args.bind.is_none()
            && bind_env.is_none()
            && config.web.bind_address.starts_with("127.0.0.1")
        {
            config.web.bind_address = "0.0.0.0:4317".into();
        }
    }
    if let Some(bind) = bind_env {
        config.web.bind_address = bind;
    }
    if let Some(bind) = args.bind {
        config.web.bind_address = bind;
    }
    if let Ok(roots_env) = std::env::var("SLOC_ALLOWED_ROOTS") {
        let roots: Vec<std::path::PathBuf> = roots_env
            .split(':')
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .collect();
        if !roots.is_empty() {
            config.discovery.allowed_scan_roots = roots;
        }
    }
    sloc_web::serve(config).await
}

// ── init handler ──────────────────────────────────────────────────────────────

fn run_init(args: &InitArgs) -> Result<()> {
    if args.output.exists() && !args.force {
        anyhow::bail!(
            "{} already exists; use --force to overwrite",
            args.output.display()
        );
    }

    let content = r##"# oxide-sloc configuration
# Generated by `oxide-sloc init`. Uncomment and adjust as needed.
# Full reference: https://github.com/oxide-sloc/oxide-sloc

[discovery]
# TIP: to scan absolutely everything in one shot, skip this file and just run
#   oxide-sloc analyze <path> --all-files
# It turns off every filter below (ignore files, excluded dirs, size cap, hidden
# files) plus vendor/generated/minified/lockfile skipping. No config needed.
# root_paths = ["."]
# Point root_paths at the repo root and list sub-folders here to scan only those trees while
# keeping git/hotspots/attribution and reported paths anchored at the root:
# scan_subdirs = ["src", "crates/foo"]   # empty = scan the whole root
# include_globs = []
# exclude_globs = []
# excluded_directories = [".git", "node_modules", "target", "vendor"]
# honor_ignore_files = true
# ignore_hidden_files = true
# follow_symlinks = false
# max_file_size_bytes = 2097152   # 2 MB
# submodule_breakdown = false

[analysis]
# enabled_languages = []   # empty = all 60 supported languages
# mixed_line_policy = "code-only"   # code-only | code-and-comment | comment-only | separate-mixed-category
# python_docstrings_as_comments = true
# generated_file_detection = true
# minified_file_detection = true
# vendor_directory_detection = true
# include_lockfiles = false
#
# IEEE 1045-1992 counting parameters:
# continuation_line_policy = "each-physical-line"  # each-physical-line | collapse-to-logical
# blank_in_block_comment_policy = "count-as-comment"  # count-as-comment | count-as-blank
# count_compiler_directives = true   # false = exclude #include/#define from code SLOC (C/C++/ObjC)

# Override extension → language mappings (e.g. treat .h as C++)
# [analysis.extension_overrides]
# "h" = "cpp"

# SLOC budget thresholds - fail CI with --fail-on-budget if exceeded.
# [analysis.budget]
# total_max = 100000        # maximum code lines across all languages (0 = unlimited)
# rust = 60000              # per-language ceiling; key = lowercase display name
# typescript = 30000

[reporting]
# report_title = "OxideSLOC Report"
# theme = "auto"   # auto | light | dark
# include_summary_charts = true
# include_skipped_files_section = true
# include_warnings_section = true
#
# Team branding (all optional):
# company_name = "Acme Corp"        # replaces "OxideSLOC" in the report header
# logo_path = "assets/logo.png"     # PNG or SVG to embed in place of the default logo
# accent_color = "#3b82f6"          # primary accent colour (#RGB or #RRGGBB)

[web]
# bind_address = "127.0.0.1:4317"
# server_mode = false

# ── Named profiles ───────────────────────────────────────────────────────────
# Use `oxide-sloc analyze --profile frontend` to apply a profile.
# Each profile overrides its entire config section when selected.
# (The singular [profile.NAME] spelling is also accepted as an alias.)
#
# [profiles.frontend]
# [profiles.frontend.discovery]
# root_paths = ["frontend"]
# exclude_globs = ["**/node_modules/**", "**/dist/**"]
# [profiles.frontend.analysis]
# enabled_languages = ["TypeScript", "JavaScript", "CSS", "HTML"]
# [profiles.frontend.reporting]
# report_title = "Frontend SLOC Report"
#
# [profiles.backend]
# [profiles.backend.discovery]
# root_paths = ["backend", "shared"]
# [profiles.backend.analysis]
# enabled_languages = ["Rust", "Python", "SQL"]
"##;

    if let Some(parent) = args.output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    std::fs::write(&args.output, content)
        .with_context(|| format!("failed to write {}", args.output.display()))?;

    eprintln!("created {}", args.output.display());
    Ok(())
}

// ── validate handler ──────────────────────────────────────────────────────────

fn validate_path_list(paths: &[std::path::PathBuf], prefix: &str) -> Vec<String> {
    paths
        .iter()
        .filter(|p| !p.exists())
        .map(|p| format!("{prefix}: '{}' does not exist", p.display()))
        .collect()
}

fn validate_glob_list(patterns: &[String], prefix: &str) -> Vec<String> {
    patterns
        .iter()
        .filter(|p| globset::Glob::new(p).is_err())
        .map(|p| format!("{prefix}: invalid glob pattern '{p}'"))
        .collect()
}

fn run_validate(args: &ValidateArgs) -> Result<()> {
    let config_path = args
        .config
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new(".oxide-sloc.toml"));

    if !config_path.exists() {
        anyhow::bail!(
            "config file not found: {} (use `oxide-sloc init` to create one)",
            config_path.display()
        );
    }

    let config = sloc_config::AppConfig::load_from_file(config_path)
        .with_context(|| format!("failed to load {}", config_path.display()))?;

    // Advisory lint: surface silently-ignored mistakes (unrecognized top-level tables,
    // a profile table that yields no usable profiles) that parse cleanly but do nothing.
    let lint_warnings = std::fs::read_to_string(config_path)
        .map(|raw| sloc_config::lint_config_str(&raw))
        .unwrap_or_default();

    let mut errors: Vec<String> = Vec::new();

    errors.extend(validate_path_list(
        &config.discovery.root_paths,
        "discovery.root_paths",
    ));
    errors.extend(validate_path_list(
        &config.discovery.allowed_scan_roots,
        "discovery.allowed_scan_roots",
    ));
    errors.extend(validate_glob_list(
        &config.discovery.include_globs,
        "discovery.include_globs",
    ));
    errors.extend(validate_glob_list(
        &config.discovery.exclude_globs,
        "discovery.exclude_globs",
    ));

    if let Some(logo) = &config.reporting.logo_path
        && !logo.exists()
    {
        errors.push(format!(
            "reporting.logo_path: '{}' does not exist",
            logo.display()
        ));
    }

    if let Some(color) = &config.reporting.accent_color
        && sloc_config::validate_hex_color(color).is_err()
    {
        errors.push(format!(
            "reporting.accent_color: '{color}' is not a valid hex colour (use #RGB or #RRGGBB)"
        ));
    }

    for name in config.profiles.keys() {
        if name.trim().is_empty() {
            errors.push("profiles: profile name must not be empty".into());
        }
    }

    if !errors.is_empty() {
        for e in &errors {
            eprintln!("error: {e}");
        }
        anyhow::bail!("{} validation error(s) found", errors.len())
    }
    for w in &lint_warnings {
        eprintln!("WARNING: {w}");
    }
    println!("config valid: {}", config_path.display());
    let profile_count = config.profiles.len();
    if profile_count > 0 {
        println!(
            "  {} profile(s): {}",
            profile_count,
            config
                .profiles
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

// ── send handler ──────────────────────────────────────────────────────────────

async fn run_send(args: SendArgs) -> Result<()> {
    if args.smtp_to.is_empty()
        && args.webhook_url.is_empty()
        && args.notify_teams.is_empty()
        && args.confluence_url.is_none()
    {
        anyhow::bail!(
            "provide at least one of --smtp-to, --webhook-url, --notify-teams, or --confluence-url"
        );
    }

    if args.smtp_pass.is_some() && std::env::var("SLOC_SMTP_PASS").is_err() {
        eprintln!(
            "WARNING: --smtp-pass exposes credentials in process listings. \
             Use the SLOC_SMTP_PASS environment variable instead."
        );
    }

    let run = read_json(&args.input)?;

    if !args.smtp_to.is_empty() {
        send_smtp(&args, &run).await?;
    }

    for url in &args.webhook_url {
        send_webhook(
            url,
            args.webhook_token.as_deref(),
            &run,
            args.allow_private_net,
        )
        .await?;
    }

    for url in &args.notify_teams {
        send_teams_card(
            url,
            &run,
            args.report_url.as_deref(),
            args.allow_private_net,
        )
        .await?;
    }

    if args.confluence_url.is_some() {
        send_confluence(&args, &run).await?;
    }

    println!("send: all deliveries completed");
    Ok(())
}

async fn send_smtp(args: &SendArgs, run: &AnalysisRun) -> Result<()> {
    let host = args.smtp_host.as_deref().ok_or_else(|| {
        anyhow::anyhow!("--smtp-host (or SLOC_SMTP_HOST) is required for SMTP delivery")
    })?;
    let from = args
        .smtp_from
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--smtp-from is required for SMTP delivery"))?;

    let html_body = render_html(run)?;
    let plain_body = format!(
        "oxide-sloc report: {} files analyzed, {} code lines\n\nSee attached HTML for the full report.",
        run.summary_totals.files_analyzed, run.summary_totals.code_lines,
    );

    for recipient in &args.smtp_to {
        let msg = Message::builder()
            .from(
                from.parse()
                    .with_context(|| format!("invalid from address: {from}"))?,
            )
            .to(recipient
                .parse()
                .with_context(|| format!("invalid recipient address: {recipient}"))?)
            .subject(format!(
                "oxide-sloc report - {}",
                run.effective_configuration.reporting.report_title
            ))
            .multipart(
                MultiPart::alternative()
                    .singlepart(
                        SinglePart::builder()
                            .header(ContentType::TEXT_PLAIN)
                            .body(plain_body.clone()),
                    )
                    .singlepart(
                        SinglePart::builder()
                            .header(ContentType::TEXT_HTML)
                            .body(html_body.clone()),
                    ),
            )
            .context("failed to build email message")?;

        let tls_params = lettre::transport::smtp::client::TlsParameters::builder(host.to_string())
            .dangerous_accept_invalid_certs(false)
            .build()
            .with_context(|| format!("failed to build TLS parameters for {host}"))?;
        let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
            .tls(lettre::transport::smtp::client::Tls::Required(tls_params))
            .port(args.smtp_port);

        if let (Some(user), Some(pass)) = (args.smtp_user.as_deref(), args.smtp_pass.as_deref()) {
            builder = builder.credentials(Credentials::new(user.to_owned(), pass.to_owned()));
        }

        let transport = builder.build();
        transport
            .send(msg)
            .await
            .with_context(|| format!("SMTP delivery to {recipient} failed"))?;

        println!("send: emailed {recipient}");
    }

    Ok(())
}

/// Hostnames that must never receive webhook payloads (cloud metadata endpoints, link-local names).
const BLOCKED_WEBHOOK_HOSTS: &[&str] = &[
    "169.254.169.254",
    "metadata.google.internal",
    "metadata.internal",
    "instance-data",
];

/// Returns `true` when `ip` falls into a range that must not receive outbound requests
/// (loopback, private RFC-1918/FC00, link-local, broadcast, unspecified, multicast).
const fn is_ip_blocked(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // Unique-local (FC00::/7)
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // Link-local (FE80::/10)
        }
    }
}

fn validate_webhook_url(raw: &str, allow_private_net: bool) -> Result<()> {
    let parsed = reqwest::Url::parse(raw).with_context(|| format!("invalid webhook URL: {raw}"))?;
    if allow_private_net {
        tracing::warn!(
            url = raw,
            "private-net webhook allowed - HTTPS and IP restrictions bypassed"
        );
        return Ok(());
    }
    if parsed.scheme() != "https" {
        anyhow::bail!(
            "webhook URL must use HTTPS (got scheme \"{}\"); \
             use --allow-private-net to send to HTTP endpoints",
            parsed.scheme()
        );
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("webhook URL has no host"))?;
    if BLOCKED_WEBHOOK_HOSTS.contains(&host) || host.to_ascii_lowercase().ends_with(".local") {
        anyhow::bail!("webhook URL host is blocked: {host}");
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>()
        && is_ip_blocked(ip)
    {
        anyhow::bail!(
            "webhook URL resolves to a blocked IP address: {ip}; \
                 use --allow-private-net to send to private addresses"
        );
    }
    Ok(())
}

async fn send_webhook(
    url: &str,
    token: Option<&str>,
    run: &AnalysisRun,
    allow_private_net: bool,
) -> Result<()> {
    validate_webhook_url(url, allow_private_net)?;

    let client = reqwest::Client::new();
    let mut req = client.post(url).json(run);

    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("webhook POST to {url} failed"))?;

    if !resp.status().is_success() {
        anyhow::bail!("webhook {url} returned HTTP {}", resp.status());
    }

    println!("send: posted to {url}");
    Ok(())
}

fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        let pos_from_right = bytes.len() - 1 - i;
        if i > 0 && pos_from_right % 3 == 2 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Build and POST a Microsoft Teams Adaptive Card summary for the given run.
///
/// The payload uses the `attachments` envelope understood by both legacy
/// Incoming Webhook connectors and Power Automate-backed webhook flows.
async fn send_teams_card(
    url: &str,
    run: &AnalysisRun,
    report_url: Option<&str>,
    allow_private_net: bool,
) -> Result<()> {
    validate_webhook_url(url, allow_private_net)?;

    let totals = &run.summary_totals;
    let title = &run.effective_configuration.reporting.report_title;

    // Build a language summary string (top 5 languages).
    let lang_lines: String = run
        .totals_by_language
        .iter()
        .take(5)
        .map(|l| {
            format!(
                "- **{}**: {} code lines ({} files)",
                l.language.display_name(),
                fmt_thousands(l.code_lines),
                l.files
            )
        })
        .collect::<Vec<_>>()
        .join("  \n");

    let facts = serde_json::json!([
        { "title": "Files Analyzed", "value": totals.files_analyzed.to_string() },
        { "title": "Code Lines",     "value": fmt_thousands(totals.code_lines) },
        { "title": "Comment Lines",  "value": fmt_thousands(totals.comment_lines) },
        { "title": "Blank Lines",    "value": fmt_thousands(totals.blank_lines) },
        { "title": "Total Physical", "value": fmt_thousands(totals.total_physical_lines) },
    ]);

    let mut body_items = vec![
        serde_json::json!({
            "type": "TextBlock",
            "text": title,
            "weight": "Bolder",
            "size": "Medium"
        }),
        serde_json::json!({
            "type": "FactSet",
            "facts": facts
        }),
    ];

    if !lang_lines.is_empty() {
        body_items.push(serde_json::json!({
            "type": "TextBlock",
            "text": "**Top Languages**",
            "weight": "Bolder",
            "spacing": "Medium"
        }));
        body_items.push(serde_json::json!({
            "type": "TextBlock",
            "text": lang_lines,
            "wrap": true
        }));
    }

    let mut actions: Vec<serde_json::Value> = Vec::new();
    if let Some(link) = report_url {
        actions.push(serde_json::json!({
            "type": "Action.OpenUrl",
            "title": "View Full Report",
            "url": link
        }));
    }

    let card = serde_json::json!({
        "type": "message",
        "attachments": [{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "content": {
                "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                "type": "AdaptiveCard",
                "version": "1.4",
                "body": body_items,
                "actions": actions
            }
        }]
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(url)
        .json(&card)
        .send()
        .await
        .with_context(|| format!("Teams webhook POST to {url} failed"))?;

    if !resp.status().is_success() {
        anyhow::bail!("Teams webhook {url} returned HTTP {}", resp.status());
    }

    println!("send: posted Teams card to {url}");
    Ok(())
}

// ── config helpers ────────────────────────────────────────────────────────────

fn load_base_config(config_path: Option<&Path>) -> Result<AppConfig> {
    let config = config_path.map_or_else(|| Ok(AppConfig::default()), AppConfig::load_from_file)?;
    // Propagate the non-secret `[git]` offline-import gate into the env sloc-git reads
    // (explicit env vars still win). Done here so `serve`, `analyze`, and `validate` all
    // honor a config-file setting without each re-implementing it.
    config.apply_git_settings_to_env();
    Ok(config)
}

fn resolve_analyze_config(args: &AnalyzeArgs) -> Result<AppConfig> {
    let mut config = load_base_config(args.config.as_deref())?;
    // Apply the named profile FIRST so it replaces the base TOML sections, then let
    // CLI flags override on top. A profile overwrites entire config sections, so
    // applying it after the CLI args would clobber them (e.g. --report-title would
    // be lost to the profile's reporting defaults). CLI arguments must always win.
    if let Some(profile) = &args.profile {
        config.apply_profile(profile)?;
    }
    apply_discovery_cli_args(&mut config, args);
    apply_analysis_cli_args(&mut config, args);
    if let Some(title) = &args.report_title {
        config.reporting.report_title.clone_from(title);
    }
    config.validate()?;
    if config.discovery.root_paths.is_empty() {
        anyhow::bail!("provide at least one PATH or configure discovery.root_paths");
    }
    Ok(config)
}

fn apply_discovery_cli_args(config: &mut AppConfig, args: &AnalyzeArgs) {
    if !args.paths.is_empty() {
        config.discovery.root_paths.clone_from(&args.paths);
    }
    // --all-files clears every filter first so explicit --include-glob / --exclude-glob
    // below (and later --enabled-language) still narrow the scan on top of it.
    if args.all_files {
        config.discovery.honor_ignore_files = false;
        config.discovery.ignore_hidden_files = false;
        config.discovery.excluded_directories.clear();
        config.discovery.max_file_size_bytes = u64::MAX;
        config.discovery.include_globs.clear();
        config.discovery.exclude_globs.clear();
    }
    if !args.subdir.is_empty() {
        config.discovery.scan_subdirs.clone_from(&args.subdir);
    }
    if !args.include_glob.is_empty() {
        config
            .discovery
            .include_globs
            .clone_from(&args.include_glob);
    }
    if !args.exclude_glob.is_empty() {
        config
            .discovery
            .exclude_globs
            .clone_from(&args.exclude_glob);
    }
    if args.no_ignore_files {
        config.discovery.honor_ignore_files = false;
    }
    if args.follow_symlinks {
        config.discovery.follow_symlinks = true;
    }
    if args.submodule_breakdown {
        config.discovery.submodule_breakdown = true;
    }
}

fn apply_analysis_cli_args(config: &mut AppConfig, args: &AnalyzeArgs) {
    // --all-files also lifts the content-level skips so nothing is dropped by heuristics.
    if args.all_files {
        config.analysis.vendor_directory_detection = false;
        config.analysis.generated_file_detection = false;
        config.analysis.minified_file_detection = false;
        config.analysis.include_lockfiles = true;
    }
    if !args.enabled_language.is_empty() {
        config
            .analysis
            .enabled_languages
            .clone_from(&args.enabled_language);
    }
    if let Some(policy) = args.mixed_line_policy {
        config.analysis.mixed_line_policy = policy;
    }
    if args.python_docstrings_as_code {
        config.analysis.python_docstrings_as_comments = false;
    }
    if let Some(policy) = args.continuation_line_policy {
        config.analysis.continuation_line_policy = policy;
    }
    if let Some(policy) = args.blank_in_block_comment_policy {
        config.analysis.blank_in_block_comment_policy = policy;
    }
    if args.no_count_compiler_directives {
        config.analysis.count_compiler_directives = false;
    }
    if let Some(cov) = &args.coverage_file {
        config.analysis.coverage_file = Some(cov.clone());
    }
    if let Some(threshold) = args.style_col_threshold {
        config.analysis.style_col_threshold = threshold;
    }
    if let Some(window) = args.activity_window {
        config.analysis.activity_window_days = Some(window);
    }
    // Attribution is on by default (config default). `--no-attribution` wins over `--attribution`.
    if args.no_attribution {
        config.analysis.attribution = false;
    } else if args.attribution {
        config.analysis.attribution = true;
    }
}

// ── terminal output ───────────────────────────────────────────────────────────

fn print_plain_summary(run: &AnalysisRun) {
    println!("files_analyzed={}", run.summary_totals.files_analyzed);
    println!("files_skipped={}", run.summary_totals.files_skipped);
    println!("physical_lines={}", run.summary_totals.total_physical_lines);
    println!("code_lines={}", run.summary_totals.code_lines);
    println!("comment_lines={}", run.summary_totals.comment_lines);
    println!("blank_lines={}", run.summary_totals.blank_lines);
    println!(
        "mixed_lines_separate={}",
        run.summary_totals.mixed_lines_separate
    );
    println!(
        "cyclomatic_complexity={}",
        run.summary_totals.cyclomatic_complexity
    );
    if let Some(lsloc) = run.summary_totals.lsloc {
        println!("lsloc={lsloc}");
    }
    println!("uloc={}", run.uloc);
    if let Some(dry) = run.dryness_pct {
        println!("dryness_pct={dry:.1}");
    }
    println!("duplicate_groups={}", run.duplicate_groups.len());
    let st = &run.summary_totals;
    println!("functions={}", st.functions);
    println!("classes={}", st.classes);
    println!("variables={}", st.variables);
    if st.variables_member + st.variables_local + st.variables_global > 0 {
        println!("variables_member={}", st.variables_member);
        println!("variables_local={}", st.variables_local);
        println!("variables_global={}", st.variables_global);
    }
    if st.macro_definitions > 0 {
        println!("macro_definitions={}", st.macro_definitions);
    }
    println!("imports={}", st.imports);
    println!("unit_tests={}", st.test_count);
    println!("test_assertions={}", st.test_assertion_count);
    println!("test_suites={}", st.test_suite_count);
    if st.coverage_lines_found > 0 {
        println!("coverage_lines_found={}", st.coverage_lines_found);
        println!("coverage_lines_hit={}", st.coverage_lines_hit);
        println!(
            "coverage_line_pct={:.1}",
            line_pct(st.coverage_lines_hit, st.coverage_lines_found)
        );
    }
    if st.coverage_functions_found > 0 {
        println!("coverage_functions_found={}", st.coverage_functions_found);
        println!("coverage_functions_hit={}", st.coverage_functions_hit);
    }
    if st.coverage_branches_found > 0 {
        println!("coverage_branches_found={}", st.coverage_branches_found);
        println!("coverage_branches_hit={}", st.coverage_branches_hit);
    }
    if let Some(ref c) = run.cocomo {
        println!("cocomo_ksloc={:.2}", c.ksloc);
        println!("cocomo_effort_person_months={:.2}", c.effort_person_months);
        println!("cocomo_duration_months={:.2}", c.duration_months);
        println!("cocomo_avg_staff={:.2}", c.avg_staff);
    }
    if let Some(ref ss) = run.style_summary {
        println!("style_files_analyzed={}", ss.files_analyzed);
        println!("style_common_indent={}", ss.common_indent_style);
        println!("style_col_threshold={}", ss.col_threshold);
        println!("style_col_compliant_pct={}", ss.line_col_compliant_pct);
        println!("style_language_groups={}", ss.by_language.len());
    }
    if !run.authors.is_empty() {
        println!("authors={}", run.authors.len());
        for a in &run.authors {
            println!(
                "author={}\t{}\tcode={}\tcomment={}\tblank={}\ttotal={}\taliases={}",
                a.canonical_name,
                a.canonical_email,
                a.counts.code_lines,
                a.counts.comment_lines,
                a.counts.blank_lines,
                a.counts.total_lines,
                a.aliases.len()
            );
        }
    }
    println!("warning_count={}", run.warnings.len());
    for warning in &run.warnings {
        println!("warning={warning}");
    }
}

fn print_totals_header(run: &AnalysisRun, col: bool) {
    // The headline line counts (files / physical / code / comment / blank) are carried by the
    // self-contained "Total" row of the language table above; this block adds only the extras.
    println!();
    println!("{}", paint!(col, "1", "SLOC Analysis Complete"));
    if run.summary_totals.files_skipped > 0 {
        println!(
            "  {}  {}",
            paint!(col, "36", "Files skipped  :"),
            run.summary_totals.files_skipped
        );
    }
    if run.summary_totals.mixed_lines_separate > 0 {
        println!(
            "  {}  {}",
            paint!(col, "36", "Mixed separate :"),
            run.summary_totals.mixed_lines_separate
        );
    }
    if run.summary_totals.cyclomatic_complexity > 0 {
        println!(
            "  {}  {}",
            paint!(col, "36", "Complexity     :"),
            run.summary_totals.cyclomatic_complexity
        );
    }
    if let Some(lsloc) = run.summary_totals.lsloc {
        println!("  {}  {}", paint!(col, "36", "Logical SLOC   :"), lsloc);
    }
    if run.uloc > 0 {
        let dry_str = run
            .dryness_pct
            .map_or(String::new(), |d| format!("  ({d:.1}% unique)"));
        println!(
            "  {}  {}{}",
            paint!(col, "36", "ULOC           :"),
            run.uloc,
            dry_str
        );
    }
    if !run.duplicate_groups.is_empty() {
        println!(
            "  {}  {} group(s)",
            paint!(col, "33", "Duplicates     :"),
            run.duplicate_groups.len()
        );
    }
    print_semantic_metrics(run, col);
    print_test_coverage(run, col);
    if let Some(ref c) = run.cocomo {
        println!();
        println!("{}", paint!(col, "1", "COCOMO I Estimate (Organic)"));
        println!(
            "  {}  {:.2} person-months",
            paint!(col, "36", "Effort         :"),
            c.effort_person_months
        );
        println!(
            "  {}  {:.2} months",
            paint!(col, "36", "Schedule       :"),
            c.duration_months
        );
        println!(
            "  {}  {:.2} avg. engineers",
            paint!(col, "36", "Team size      :"),
            c.avg_staff
        );
    }
}

/// Line-coverage percentage helper for terminal display.
#[allow(clippy::cast_precision_loss)]
fn line_pct(hit: u64, found: u64) -> f64 {
    if found == 0 {
        0.0
    } else {
        hit as f64 / found as f64 * 100.0
    }
}

/// Print structural symbol counts (functions / classes / variables / imports) when any are
/// detected. These are best-effort lexical counts, not full semantic analysis.
fn print_semantic_metrics(run: &AnalysisRun, col: bool) {
    let s = &run.summary_totals;
    if s.functions == 0 && s.classes == 0 && s.variables == 0 && s.imports == 0 {
        return;
    }
    println!();
    println!("{}", paint!(col, "1", "Semantic Metrics"));
    println!(
        "  {}  {}",
        paint!(col, "36", "Functions      :"),
        paint!(col, "32", s.functions)
    );
    if s.classes > 0 {
        println!("  {}  {}", paint!(col, "36", "Classes/Types  :"), s.classes);
    }
    if s.variables > 0 {
        // For C/C++ the total splits into member/local/global; annotate inline when tracked.
        let breakdown = if s.variables_member + s.variables_local + s.variables_global > 0 {
            // Scope is only tracked for C/C++; label it so the subset does not imply it sums to
            // the (possibly multi-language) total.
            format!(
                "  (C/C++: {} member, {} local, {} global)",
                s.variables_member, s.variables_local, s.variables_global
            )
        } else {
            String::new()
        };
        println!(
            "  {}  {}{}",
            paint!(col, "36", "Variables      :"),
            s.variables,
            paint!(col, "2", breakdown)
        );
    }
    if s.macro_definitions > 0 {
        println!(
            "  {}  {}",
            paint!(col, "36", "Macro consts   :"),
            s.macro_definitions
        );
    }
    if s.imports > 0 {
        println!("  {}  {}", paint!(col, "36", "Imports        :"), s.imports);
    }
}

/// Print unit-test and coverage metrics when any tests are detected or coverage was ingested.
fn print_test_coverage(run: &AnalysisRun, col: bool) {
    let s = &run.summary_totals;
    let has_tests = s.test_count > 0 || s.test_assertion_count > 0 || s.test_suite_count > 0;
    let has_cov = s.coverage_lines_found > 0;
    if !has_tests && !has_cov {
        return;
    }
    println!();
    println!("{}", paint!(col, "1", "Tests & Coverage"));
    if has_tests {
        println!(
            "  {}  {}",
            paint!(col, "36", "Unit tests     :"),
            paint!(col, "32;1", s.test_count)
        );
        if s.test_assertion_count > 0 {
            println!(
                "  {}  {}",
                paint!(col, "36", "Assertions     :"),
                s.test_assertion_count
            );
        }
        if s.test_suite_count > 0 {
            println!(
                "  {}  {}",
                paint!(col, "36", "Test suites    :"),
                s.test_suite_count
            );
        }
    }
    if has_cov {
        println!(
            "  {}  {:.1}%  ({} / {} lines)",
            paint!(col, "36", "Line coverage  :"),
            line_pct(s.coverage_lines_hit, s.coverage_lines_found),
            s.coverage_lines_hit,
            s.coverage_lines_found
        );
        if s.coverage_functions_found > 0 {
            println!(
                "  {}  {:.1}%  ({} / {} functions)",
                paint!(col, "36", "Func coverage  :"),
                line_pct(s.coverage_functions_hit, s.coverage_functions_found),
                s.coverage_functions_hit,
                s.coverage_functions_found
            );
        }
        if s.coverage_branches_found > 0 {
            println!(
                "  {}  {:.1}%  ({} / {} branches)",
                paint!(col, "36", "Branch coverage:"),
                line_pct(s.coverage_branches_hit, s.coverage_branches_found),
                s.coverage_branches_hit,
                s.coverage_branches_found
            );
        }
    }
}

fn print_language_table(run: &AnalysisRun, col: bool) {
    if run.totals_by_language.is_empty() {
        return;
    }
    println!();
    println!("{}", paint!(col, "1", "By Language"));
    println!(
        "  {:<14} {:>6} {:>8} {:>9} {:>7} {:>8}",
        paint!(col, "2", "Language"),
        paint!(col, "2", "Files"),
        paint!(col, "2", "Code"),
        paint!(col, "2", "Comments"),
        paint!(col, "2", "Blank"),
        paint!(col, "2", "Total"),
    );
    for lang in &run.totals_by_language {
        println!(
            "  {:<14} {:>6} {:>8} {:>9} {:>7} {:>8}",
            lang.language.display_name(),
            lang.files,
            lang.code_lines,
            lang.comment_lines,
            lang.blank_lines,
            lang.total_physical_lines,
        );
    }
    // Self-contained total row so the table reads at a glance like tokei/scc. Pad the plain
    // values first, then colour the whole line - wrapping individual fields in `paint!` would
    // let ANSI codes count toward the column width and break alignment under colour.
    let t = &run.summary_totals;
    let total_row = format!(
        "  {:<14} {:>6} {:>8} {:>9} {:>7} {:>8}",
        "Total",
        t.files_analyzed,
        t.code_lines,
        t.comment_lines,
        t.blank_lines,
        t.total_physical_lines,
    );
    println!("  {}", paint!(col, "2", "-".repeat(57)));
    println!("{}", paint!(col, "1", total_row));
}

fn print_per_file_table(run: &AnalysisRun, col: bool) {
    if run.per_file_records.is_empty() {
        return;
    }
    println!();
    println!("{}", paint!(col, "1", "Per-File Detail"));
    for file in &run.per_file_records {
        let sub_tag = file
            .submodule
            .as_deref()
            .map(|s| format!("[{s}] "))
            .unwrap_or_default();
        println!(
            "  {:<50} {:<14} code={:<6} comment={:<6} blank={:<6}",
            truncate(&format!("{sub_tag}{}", file.relative_path), 50),
            file.language
                .map_or_else(|| "-".into(), |l| l.display_name().to_string()),
            file.effective_counts.code_lines,
            file.effective_counts.comment_lines,
            file.effective_counts.blank_lines,
        );
    }
}

fn print_style_summary(run: &AnalysisRun, col: bool) {
    let Some(ref ss) = run.style_summary else {
        return;
    };
    println!();
    println!("{}", paint!(col, "1", "Code Style Analysis"));
    println!(
        "  {}  {}  |  {}  {}  |  {}  {}  |  {}  {}",
        paint!(col, "36", "Files:"),
        paint!(col, "32", ss.files_analyzed),
        paint!(col, "36", "Groups:"),
        ss.by_language.len(),
        paint!(col, "36", "Indent:"),
        ss.common_indent_style,
        paint!(col, "36", format!("{}-Col:", ss.col_threshold)),
        paint!(col, "32;1", format!("{}%", ss.line_col_compliant_pct)),
    );
    for grp in &ss.by_language {
        let guides: String = grp
            .guide_avg_scores
            .iter()
            .take(3)
            .map(|(name, score)| format!("{name} {score}%"))
            .collect::<Vec<_>>()
            .join("  |  ");
        println!(
            "  {} ({} files): {}",
            paint!(col, "33", &grp.language_family),
            grp.files_count,
            guides,
        );
    }
}

fn print_submodule_table(run: &AnalysisRun, col: bool) {
    if run.submodule_summaries.is_empty() {
        return;
    }
    println!();
    println!("{}", paint!(col, "1", "By Submodule"));
    for sub in &run.submodule_summaries {
        println!(
            "  {:<30} files={:<4} code={:<6} comment={:<6} blank={:<6}",
            truncate(&sub.name, 30),
            sub.files_analyzed,
            sub.code_lines,
            sub.comment_lines,
            sub.blank_lines,
        );
    }
}

fn print_summary(run: &AnalysisRun, per_file: bool, plain: bool) {
    if plain {
        print_plain_summary(run);
        return;
    }

    let col = color_enabled();
    // Lead with the per-language table (the headline most users came for, like tokei/scc),
    // then the richer totals and derived metrics below it.
    print_language_table(run, col);
    print_totals_header(run, col);
    if per_file {
        print_per_file_table(run, col);
    }
    print_submodule_table(run, col);
    print_style_summary(run, col);
    print_ownership_table(run, col);

    if !run.warnings.is_empty() {
        println!();
        println!(
            "  {} {}",
            paint!(col, "33", "Warnings:"),
            run.warnings.len()
        );
        for warning in &run.warnings {
            println!("    {} {warning}", paint!(col, "33", "-"));
        }
    }
}

/// Render the per-author code-ownership table (blame-based). No-op when attribution was not
/// requested or the scan root was not a git repo (`run.authors` empty).
fn print_ownership_table(run: &AnalysisRun, col: bool) {
    if run.authors.is_empty() {
        return;
    }
    let total_code: u64 = run.authors.iter().map(|a| a.counts.code_lines).sum();
    println!();
    println!("  {}", paint!(col, "1", "Code Ownership (git blame)"));
    println!(
        "    {:<28} {:>10} {:>10} {:>8} {:>7}",
        "Author", "Code", "Comment", "Blank", "Code %"
    );
    for a in &run.authors {
        let pct = if total_code > 0 {
            a.counts.code_lines as f64 / total_code as f64 * 100.0
        } else {
            0.0
        };
        let mut name = a.canonical_name.clone();
        if name.chars().count() > 28 {
            name = format!("{}…", name.chars().take(27).collect::<String>());
        }
        println!(
            "    {:<28} {:>10} {:>10} {:>8} {:>6.1}%",
            name, a.counts.code_lines, a.counts.comment_lines, a.counts.blank_lines, pct
        );
    }
    println!(
        "    {} contributor(s); same-email identities auto-merged. Cross-account merges are a \
         later step.",
        run.authors.len()
    );
}

fn fmt_delta(col: bool, v: i64) -> String {
    match v.cmp(&0) {
        std::cmp::Ordering::Greater => paint!(col, "32", format!("+{v}")),
        std::cmp::Ordering::Less => paint!(col, "31", v.to_string()),
        std::cmp::Ordering::Equal => paint!(col, "2", "0"),
    }
}

/// Aggregate real per-file line churn (multiset-diff) across the comparison. `None` when no file
/// carried usable per-line hashes (e.g. comparing pre-Tier-2 run JSONs), so callers can omit the
/// figure rather than print a misleading zero.
fn total_line_churn(cmp: &ScanComparison) -> Option<(i64, i64)> {
    let mut any = false;
    let mut added = 0i64;
    let mut removed = 0i64;
    for f in &cmp.file_deltas {
        if let (Some(a), Some(r)) = (f.added_lines, f.removed_lines) {
            any = true;
            added += a;
            removed += r;
        }
    }
    any.then_some((added, removed))
}

fn print_diff_summary(cmp: &ScanComparison, plain: bool) {
    let s = &cmp.summary;
    let churn = total_line_churn(cmp);

    if plain {
        println!("baseline_run_id={}", s.baseline_run_id);
        println!("current_run_id={}", s.current_run_id);
        println!("files_added={}", cmp.files_added);
        println!("files_removed={}", cmp.files_removed);
        println!("files_modified={}", cmp.files_modified);
        println!("files_unchanged={}", cmp.files_unchanged);
        println!("files_total={}", cmp.files_total);
        println!("code_lines_delta={}", s.code_lines_delta);
        println!("comment_lines_delta={}", s.comment_lines_delta);
        println!("blank_lines_delta={}", s.blank_lines_delta);
        println!("total_lines_delta={}", s.total_lines_delta);
        if let Some((added, removed)) = churn {
            println!("code_lines_added={added}");
            println!("code_lines_removed={removed}");
        }
        for c in &s.work_since_last_scan {
            println!("work_{}={}", c.category, c.count);
        }
        return;
    }

    let col = color_enabled();

    println!("{}", paint!(col, "1", "SLOC Diff"));
    println!("  Baseline : {}", s.baseline_run_id);
    println!("  Current  : {}", s.current_run_id);
    println!();
    println!(
        "  Files  added={} removed={} modified={} unchanged={} total={}",
        paint!(col, "32", cmp.files_added),
        paint!(col, "31", cmp.files_removed),
        paint!(col, "33", cmp.files_modified),
        paint!(col, "2", cmp.files_unchanged),
        paint!(col, "1", cmp.files_total),
    );
    println!("  Code Δ   : {}", fmt_delta(col, s.code_lines_delta));
    println!("  Comment Δ: {}", fmt_delta(col, s.comment_lines_delta));
    println!("  Blank Δ  : {}", fmt_delta(col, s.blank_lines_delta));
    println!("  Total Δ  : {}", fmt_delta(col, s.total_lines_delta));
    if let Some((added, removed)) = churn {
        println!(
            "  Line churn: {} added, {} removed",
            paint!(col, "32", added),
            paint!(col, "31", removed),
        );
    }
    if !s.work_since_last_scan.is_empty() {
        let parts: Vec<String> = s
            .work_since_last_scan
            .iter()
            .map(|c| {
                let (label, _) = sloc_core::branch_category_display(&c.category);
                format!("{} {}", c.count, label)
            })
            .collect();
        println!("  Work since: {}", parts.join(", "));
    }

    let changed: Vec<_> = cmp
        .file_deltas
        .iter()
        .filter(|f| f.status != sloc_core::FileChangeStatus::Unchanged)
        .take(20)
        .collect();

    if !changed.is_empty() {
        println!();
        println!("{}", paint!(col, "1", "Changed Files (top 20)"));
        for f in changed {
            let status_str = match f.status {
                sloc_core::FileChangeStatus::Added => paint!(col, "32", "A"),
                sloc_core::FileChangeStatus::Removed => paint!(col, "31", "D"),
                sloc_core::FileChangeStatus::Modified => paint!(col, "33", "M"),
                sloc_core::FileChangeStatus::Unchanged => paint!(col, "2", " "),
            };
            let churn = match (f.added_lines, f.removed_lines) {
                (Some(a), Some(r)) if a != 0 || r != 0 => format!("  (+{a}/-{r})"),
                _ => String::new(),
            };
            println!(
                "  {} {:<50} code {}{}",
                status_str,
                truncate(&f.relative_path, 50),
                fmt_delta(col, f.code_delta),
                churn,
            );
        }
    }
}

// ── utilities ─────────────────────────────────────────────────────────────────

fn truncate(input: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if input.chars().count() <= width {
        return input.to_string();
    }
    let keep_chars = width.saturating_sub(1);
    let cut = input
        .char_indices()
        .nth(keep_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(input.len());
    format!("{}…", &input[..cut])
}

/// Handle `--open` for an analyze run: launch the HTML report in the default
/// browser (when one was written) and reveal the primary artifact in the OS file
/// manager. Falls back to opening the output directory, or a note, when nothing
/// openable was produced.
fn open_outputs(args: &AnalyzeArgs, quiet: bool) {
    let primary = args
        .html_out
        .as_deref()
        .or(args.json_out.as_deref())
        .or(args.csv_out.as_deref())
        .or(args.xlsx_out.as_deref())
        .or(args.pdf_out.as_deref());
    match primary {
        Some(file) => {
            // Browser launch only makes sense for the HTML report.
            if let Some(html) = &args.html_out {
                open_default_app(html);
            }
            reveal_in_file_manager(file);
        }
        None => match &args.out_dir {
            Some(dir) => open_default_app(dir),
            None if !quiet => {
                eprintln!("note: --open had nothing to open (no output artifacts written)")
            }
            None => {}
        },
    }
}

/// Absolutize and native-normalize a path for the OS shell / file manager.
/// explorer.exe (and, to a lesser extent, `open` / `xdg-open`) cannot resolve
/// CWD-relative or forward-slash paths and silently fall back to a default folder,
/// so we anchor against the current directory and switch to backslashes on Windows.
fn native_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    #[cfg(target_os = "windows")]
    let out = PathBuf::from(abs.to_string_lossy().replace('/', "\\"));
    #[cfg(not(target_os = "windows"))]
    let out = abs;
    out
}

/// Open a file or directory in its default application (a browser, for HTML).
fn open_default_app(path: &Path) {
    let p = native_path(path);
    #[cfg(target_os = "windows")]
    {
        // explorer.exe receives the path as a single, non-shell argument;
        // `cmd /c start` is shell-parsed and mishandles `&`, `%`, `^` in paths.
        let _ = std::process::Command::new("explorer").arg(&p).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&p).spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&p).spawn();
    }
}

/// Reveal a file in the OS file manager, selecting it where the platform supports
/// it (Explorer `/select`, Finder `open -R`); elsewhere open its parent directory.
fn reveal_in_file_manager(path: &Path) {
    let p = native_path(path);
    #[cfg(target_os = "windows")]
    {
        // `/select,<path>` as a single argument highlights the file in Explorer.
        let mut arg = std::ffi::OsString::from("/select,");
        arg.push(p.as_os_str());
        let _ = std::process::Command::new("explorer").arg(arg).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg("-R").arg(&p).spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let dir = p
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| p.clone());
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

// Write diff as XLSX - thin wrapper delegating to sloc_report
fn write_diff_xlsx(cmp: &ScanComparison, path: &Path) -> Result<()> {
    sloc_report::write_diff_xlsx(cmp, path)
}

// ── Confluence delivery ───────────────────────────────────────────────────────

fn build_confluence_auth(username: Option<&str>, token: &str) -> String {
    atlassian_auth(username, token)
}

async fn confluence_upsert_cloud(
    client: &reqwest::Client,
    base_url: &str,
    auth: &str,
    space: &str,
    page_title: &str,
    body_html: &str,
    parent_id: Option<&str>,
) -> Result<()> {
    let space_resp: serde_json::Value = client
        .get(format!(
            "{base_url}/wiki/api/v2/spaces?keys={space}&limit=1"
        ))
        .header("Authorization", auth)
        .header("Accept", "application/json")
        .send()
        .await
        .context("Confluence space lookup")?
        .json()
        .await
        .context("Confluence space response")?;

    let space_id = space_resp["results"][0]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Confluence space '{space}' not found"))?
        .to_owned();

    let enc_title = percent_encode(page_title);
    let find_resp: serde_json::Value = client
        .get(format!(
            "{base_url}/wiki/api/v2/pages?spaceId={space_id}&title={enc_title}&limit=1&expand=version"
        ))
        .header("Authorization", auth)
        .header("Accept", "application/json")
        .send()
        .await?
        .json()
        .await?;

    let existing_id = find_resp["results"][0]["id"].as_str().map(str::to_owned);
    let existing_ver = find_resp["results"][0]["version"]["number"]
        .as_u64()
        // Confluence version numbers are tiny; truncation is not possible in practice.
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX));

    if let (Some(page_id), Some(ver)) = (existing_id, existing_ver) {
        let payload = serde_json::json!({
            "version": { "number": ver + 1 },
            "title": page_title,
            "body": { "representation": "storage", "value": body_html }
        });
        let resp = client
            .put(format!("{base_url}/wiki/api/v2/pages/{page_id}"))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Confluence update failed (HTTP {})", resp.status());
        }
        println!("send: updated Confluence page '{page_title}' (id: {page_id})");
    } else {
        let mut payload = serde_json::json!({
            "spaceId": space_id,
            "title": page_title,
            "body": { "representation": "storage", "value": body_html }
        });
        if let Some(pid) = parent_id {
            payload["parentId"] = serde_json::Value::String(pid.to_owned());
        }
        let resp = client
            .post(format!("{base_url}/wiki/api/v2/pages"))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Confluence create failed (HTTP {status}): {body}");
        }
        let created: serde_json::Value = resp.json().await?;
        let new_id = created["id"].as_str().unwrap_or("?");
        println!("send: created Confluence page '{page_title}' (id: {new_id})");
    }
    Ok(())
}

async fn confluence_upsert_server(
    client: &reqwest::Client,
    base_url: &str,
    auth: &str,
    space: &str,
    page_title: &str,
    body_html: &str,
    parent_id: Option<&str>,
) -> Result<()> {
    let enc_title = percent_encode(page_title);
    let find_resp: serde_json::Value = client
        .get(format!(
            "{base_url}/rest/api/content?spaceKey={space}&title={enc_title}&type=page&expand=version&limit=1"
        ))
        .header("Authorization", auth)
        .header("Accept", "application/json")
        .send()
        .await?
        .json()
        .await?;

    let existing_id = find_resp["results"][0]["id"].as_str().map(str::to_owned);
    let existing_ver = find_resp["results"][0]["version"]["number"]
        .as_u64()
        // Confluence version numbers are tiny; truncation is not possible in practice.
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX));

    if let (Some(page_id), Some(ver)) = (existing_id, existing_ver) {
        let payload = serde_json::json!({
            "version": { "number": ver + 1 },
            "type": "page",
            "title": page_title,
            "space": { "key": space },
            "body": { "storage": { "value": body_html, "representation": "storage" } }
        });
        let resp = client
            .put(format!("{base_url}/rest/api/content/{page_id}"))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Confluence update failed (HTTP {})", resp.status());
        }
        println!("send: updated Confluence page '{page_title}' (id: {page_id})");
    } else {
        let mut payload = serde_json::json!({
            "type": "page",
            "space": { "key": space },
            "title": page_title,
            "body": { "storage": { "value": body_html, "representation": "storage" } }
        });
        if let Some(pid) = parent_id {
            payload["ancestors"] = serde_json::json!([{ "id": pid }]);
        }
        let resp = client
            .post(format!("{base_url}/rest/api/content"))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Confluence create failed (HTTP {status}): {body}");
        }
        let created: serde_json::Value = resp.json().await?;
        let new_id = created["id"].as_str().unwrap_or("?");
        println!("send: created Confluence page '{page_title}' (id: {new_id})");
    }
    Ok(())
}

async fn send_confluence(args: &SendArgs, run: &AnalysisRun) -> Result<()> {
    let base_url = args
        .confluence_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--confluence-url is required"))?
        .trim_end_matches('/');
    let token = args.confluence_token.as_deref().ok_or_else(|| {
        anyhow::anyhow!("--confluence-token (or SLOC_CONFLUENCE_TOKEN) is required")
    })?;
    let space = args.confluence_space.as_deref().ok_or_else(|| {
        anyhow::anyhow!("--confluence-space (or SLOC_CONFLUENCE_SPACE) is required")
    })?;

    let page_title = args
        .confluence_page_title
        .as_deref()
        .unwrap_or(&run.effective_configuration.reporting.report_title);

    let report_url = args
        .confluence_report_url
        .as_deref()
        .or(args.report_url.as_deref());

    let body_html = sloc_report::render_confluence_storage(run, report_url);
    let auth = build_confluence_auth(args.confluence_username.as_deref(), token);
    let client = reqwest::Client::new();
    let parent_id = args.confluence_parent_id.as_deref();

    match detect_tier(base_url) {
        AtlassianTier::Cloud => {
            confluence_upsert_cloud(
                &client, base_url, &auth, space, page_title, &body_html, parent_id,
            )
            .await
        }
        AtlassianTier::ServerDc => {
            confluence_upsert_server(
                &client, base_url, &auth, space, page_title, &body_html, parent_id,
            )
            .await
        }
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                write!(out, "{b:02X}").expect("write to String is infallible");
            }
        }
    }
    out
}

// ── pr-comment handler ────────────────────────────────────────────────────────

async fn run_pr_comment(args: PrCommentArgs) -> Result<()> {
    let current = read_json(&args.current)
        .with_context(|| format!("failed to read current: {}", args.current.display()))?;

    let comparison = if let Some(baseline_path) = &args.baseline {
        let baseline = read_json(baseline_path)
            .with_context(|| format!("failed to read baseline: {}", baseline_path.display()))?;
        Some(compute_delta(&baseline, &current))
    } else {
        None
    };

    let body = build_pr_comment_body(&current, comparison.as_ref(), args.report_url.as_deref());

    match args.provider {
        VcsProvider::GitHub => {
            post_github_comment(&args, &body).await?;
        }
        VcsProvider::GitLab => {
            post_gitlab_comment(&args, &body).await?;
        }
        VcsProvider::Bitbucket => {
            post_bitbucket_comment(&args, &body).await?;
        }
        VcsProvider::AzureDevOps => {
            post_azure_comment(&args, &body).await?;
        }
        VcsProvider::Gitea => {
            post_gitea_comment(&args, &body).await?;
        }
    }

    println!("pr-comment: posted comment to PR #{}", args.pr_number);
    Ok(())
}

fn build_pr_comment_body(
    run: &AnalysisRun,
    comparison: Option<&ScanComparison>,
    report_url: Option<&str>,
) -> String {
    let totals = &run.summary_totals;
    let mut out = String::new();

    out.push_str("## SLOC Report\n\n");

    // Summary table
    out.push_str("| Metric | Value |\n");
    out.push_str("|--------|-------|\n");
    writeln!(out, "| Files analyzed | {} |", totals.files_analyzed).expect("infallible");
    writeln!(out, "| Code lines | {} |", fmt_thousands(totals.code_lines)).expect("infallible");
    writeln!(
        out,
        "| Comment lines | {} |",
        fmt_thousands(totals.comment_lines)
    )
    .expect("infallible");
    writeln!(
        out,
        "| Blank lines | {} |",
        fmt_thousands(totals.blank_lines)
    )
    .expect("infallible");

    // Delta section
    if let Some(cmp) = comparison {
        let s = &cmp.summary;
        let sign = |v: i64| {
            if v >= 0 {
                format!("+{v}")
            } else {
                v.to_string()
            }
        };
        out.push_str("\n### Changes vs. Target Branch\n\n");
        out.push_str("| | Delta |\n");
        out.push_str("|--|-------|\n");
        writeln!(out, "| Code Δ | {} |", sign(s.code_lines_delta)).expect("infallible");
        writeln!(out, "| Comment Δ | {} |", sign(s.comment_lines_delta)).expect("infallible");
        writeln!(out, "| Blank Δ | {} |", sign(s.blank_lines_delta)).expect("infallible");
        writeln!(
            out,
            "| Files | +{} added / -{} removed / ~{} modified / {} total |",
            cmp.files_added, cmp.files_removed, cmp.files_modified, cmp.files_total
        )
        .expect("infallible");
    }

    // Top languages
    if !run.totals_by_language.is_empty() {
        out.push_str("\n<details><summary>Language breakdown</summary>\n\n");
        out.push_str("| Language | Files | Code | Comments | Blank |\n");
        out.push_str("|----------|-------|------|----------|-------|\n");
        for l in run.totals_by_language.iter().take(10) {
            writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                l.language.display_name(),
                l.files,
                l.code_lines,
                l.comment_lines,
                l.blank_lines,
            )
            .expect("infallible");
        }
        out.push_str("\n</details>\n");
    }

    if let Some(url) = report_url {
        writeln!(out, "\n[View full report]({url})").expect("infallible");
    }

    out.push_str("\n*Generated by [oxide-sloc](https://github.com/oxide-sloc/oxide-sloc)*\n");
    out
}

async fn post_github_comment(args: &PrCommentArgs, body: &str) -> Result<()> {
    let base = args
        .api_url
        .as_deref()
        .unwrap_or("https://api.github.com")
        .trim_end_matches('/');
    let url = format!(
        "{base}/repos/{}/issues/{}/comments",
        args.repo, args.pr_number
    );

    validate_webhook_url(&url, args.allow_private_net)?;

    let payload = serde_json::json!({ "body": body });
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", args.token))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "oxide-sloc")
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("GitHub API POST to {url} failed"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("GitHub API returned HTTP {status}: {text}");
    }
    Ok(())
}

async fn post_gitlab_comment(args: &PrCommentArgs, body: &str) -> Result<()> {
    let base = args
        .api_url
        .as_deref()
        .unwrap_or("https://gitlab.com")
        .trim_end_matches('/');
    // GitLab encodes the namespace/project as URL-encoded path for the API.
    let encoded_repo = percent_encode(&args.repo);
    let url = format!(
        "{base}/api/v4/projects/{encoded_repo}/merge_requests/{}/notes",
        args.pr_number
    );

    validate_webhook_url(&url, args.allow_private_net)?;

    let payload = serde_json::json!({ "body": body });
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("PRIVATE-TOKEN", &args.token)
        .header("Content-Type", "application/json")
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("GitLab API POST to {url} failed"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("GitLab API returned HTTP {status}: {text}");
    }
    Ok(())
}

/// Bitbucket Cloud lives at `bitbucket.org`; anything else (or an explicit
/// workspace being absent while the host is custom) is treated as Server/DC.
/// A `--workspace` value is only meaningful on Cloud, so its presence is a
/// strong Cloud signal.
fn bitbucket_is_cloud(base_url: &str, workspace: Option<&str>) -> bool {
    workspace.is_some() || base_url.to_lowercase().contains("bitbucket.org")
}

async fn post_bitbucket_comment(args: &PrCommentArgs, body: &str) -> Result<()> {
    let base = args
        .api_url
        .as_deref()
        .unwrap_or("https://api.bitbucket.org")
        .trim_end_matches('/');
    let auth = atlassian_auth(args.bitbucket_user.as_deref(), &args.token);

    let (url, payload) = if bitbucket_is_cloud(base, args.workspace.as_deref()) {
        let ws = args.workspace.as_deref().ok_or_else(|| {
            anyhow::anyhow!("--workspace (or SLOC_BB_WORKSPACE) is required for Bitbucket Cloud")
        })?;
        let url = format!(
            "{base}/2.0/repositories/{ws}/{}/pullrequests/{}/comments",
            args.repo, args.pr_number
        );
        (url, serde_json::json!({ "content": { "raw": body } }))
    } else {
        // Server/DC keys the repo as PROJECT/repo.
        let (proj, slug) = args.repo.split_once('/').ok_or_else(|| {
            anyhow::anyhow!("Bitbucket Server/DC --repo must be in PROJECT/repo form")
        })?;
        let url = format!(
            "{base}/rest/api/1.0/projects/{proj}/repos/{slug}/pull-requests/{}/comments",
            args.pr_number
        );
        (url, serde_json::json!({ "text": body }))
    };

    atlassian_ssrf_check(&url, args.allow_private_net)?;

    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Authorization", &auth)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("Bitbucket API POST to {url} failed"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("Bitbucket API returned HTTP {status}: {text}");
    }
    Ok(())
}

/// Gitea (and API-compatible forks such as Forgejo) expose a GitHub-shaped REST
/// API. A PR comment is an issue comment: `POST
/// /api/v1/repos/{owner}/{repo}/issues/{index}/comments`, authenticated with the
/// `token <token>` scheme. There is no public default host, so `--api-url` (or
/// `SLOC_VCS_API_URL`) is required.
async fn post_gitea_comment(args: &PrCommentArgs, body: &str) -> Result<()> {
    let base = args
        .api_url
        .as_deref()
        .ok_or_else(|| {
            anyhow::anyhow!("--api-url (or SLOC_VCS_API_URL) is required for Gitea (self-hosted)")
        })?
        .trim_end_matches('/');
    let url = format!(
        "{base}/api/v1/repos/{}/issues/{}/comments",
        args.repo, args.pr_number
    );

    validate_webhook_url(&url, args.allow_private_net)?;

    let payload = serde_json::json!({ "body": body });
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Authorization", format!("token {}", args.token))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("Gitea API POST to {url} failed"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("Gitea API returned HTTP {status}: {text}");
    }
    Ok(())
}

/// Azure DevOps attaches PR comments as a *thread*: `POST
/// {org}/{project}/_apis/git/repositories/{repo}/pullRequests/{id}/threads`.
/// `--api-url` is the org base (`https://dev.azure.com/{org}`) and `--repo` is
/// `project/repo`. A personal access token authenticates as HTTP Basic with an
/// empty username (`:PAT`), the scheme Azure requires for PATs.
async fn post_azure_comment(args: &PrCommentArgs, body: &str) -> Result<()> {
    use base64::Engine as _;

    let base = args
        .api_url
        .as_deref()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "--api-url (or SLOC_VCS_API_URL) is required for Azure DevOps \
                 (the org base, e.g. https://dev.azure.com/myorg)"
            )
        })?
        .trim_end_matches('/');
    let (project, repo) = args
        .repo
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("Azure DevOps --repo must be in project/repo form"))?;
    let url = format!(
        "{base}/{project}/_apis/git/repositories/{repo}/pullRequests/{}/threads?api-version=7.1",
        args.pr_number
    );

    validate_webhook_url(&url, args.allow_private_net)?;

    // Azure PATs authenticate as Basic ":<PAT>" (empty username).
    let auth = {
        let enc = base64::engine::general_purpose::STANDARD.encode(format!(":{}", args.token));
        format!("Basic {enc}")
    };
    // commentType 1 = text; thread status 1 = active.
    let payload = serde_json::json!({
        "comments": [ { "parentCommentId": 0, "content": body, "commentType": 1 } ],
        "status": 1
    });
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("Azure DevOps API POST to {url} failed"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("Azure DevOps API returned HTTP {status}: {text}");
    }
    Ok(())
}

// ── jira handler ──────────────────────────────────────────────────────────────

async fn run_jira(args: JiraArgs) -> Result<()> {
    let base = args
        .jira_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--jira-url (or SLOC_JIRA_URL) is required"))?
        .trim_end_matches('/');
    let token = args
        .jira_token
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--jira-token (or SLOC_JIRA_TOKEN) is required"))?;
    let issue = args
        .issue_key
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--issue-key (or SLOC_JIRA_ISSUE) is required"))?;

    let run = read_json(&args.current)
        .with_context(|| format!("failed to read current: {}", args.current.display()))?;
    // A baseline is accepted for symmetry with pr-comment; the delta is folded
    // into the rendered summary body by the shared renderers.
    if let Some(baseline_path) = &args.baseline {
        read_json(baseline_path)
            .with_context(|| format!("failed to read baseline: {}", baseline_path.display()))?;
    }

    let tier = detect_tier(base);
    // Jira Cloud is REST v3 (ADF bodies); Server/DC is REST v2 (wiki markup).
    let api = match tier {
        AtlassianTier::Cloud => "3",
        AtlassianTier::ServerDc => "2",
    };
    let auth = atlassian_auth(args.jira_username.as_deref(), token);
    let report_url = args.report_url.as_deref();

    // Only the custom-field write is a PUT; comment and remote-link are POSTs.
    let use_put = matches!(args.mode, JiraMode::Field);
    let (url, payload) = match args.mode {
        JiraMode::Comment => {
            let url = format!("{base}/rest/api/{api}/issue/{issue}/comment");
            let body = match tier {
                AtlassianTier::Cloud => {
                    serde_json::json!({ "body": atlassian::render_adf_summary(&run, report_url) })
                }
                AtlassianTier::ServerDc => {
                    serde_json::json!({ "body": atlassian::render_wiki_summary(&run, report_url) })
                }
            };
            (url, body)
        }
        JiraMode::RemoteLink => {
            let target = report_url.ok_or_else(|| {
                anyhow::anyhow!("--report-url is required for --mode remote-link")
            })?;
            let url = format!("{base}/rest/api/{api}/issue/{issue}/remotelink");
            let body = serde_json::json!({
                "object": {
                    "url": target,
                    "title": "oxide-sloc SLOC report",
                    "summary": atlassian::summary_oneline(&run),
                }
            });
            (url, body)
        }
        JiraMode::Field => {
            let field = args
                .field_id
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("--field-id is required for --mode field"))?;
            let url = format!("{base}/rest/api/{api}/issue/{issue}");
            let body = serde_json::json!({
                "fields": { field: atlassian::summary_oneline(&run) }
            });
            (url, body)
        }
    };

    atlassian_ssrf_check(&url, args.allow_private_net)?;

    let method = if use_put { "PUT" } else { "POST" };
    if args.dry_run {
        println!("jira: DRY-RUN {method} {url}");
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        return Ok(());
    }

    let client = reqwest::Client::new();
    let req = if use_put {
        client.put(&url)
    } else {
        client.post(&url)
    };
    let resp = req
        .header("Authorization", &auth)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("Jira API {method} to {url} failed"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("Jira API returned HTTP {status}: {text}");
    }

    let what = match args.mode {
        JiraMode::Comment => "comment",
        JiraMode::RemoteLink => "remote link",
        JiraMode::Field => "field update",
    };
    println!("jira: posted {what} to {issue}");
    Ok(())
}

// ── bitbucket-status handler ────────────────────────────────────────────────--

async fn run_bitbucket_status(args: BitbucketStatusArgs) -> Result<()> {
    let base = args
        .bitbucket_url
        .as_deref()
        .unwrap_or("https://api.bitbucket.org")
        .trim_end_matches('/');
    let token = args
        .token
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--token (or SLOC_BB_TOKEN) is required"))?;
    let commit = args
        .commit
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--commit (or SLOC_BB_COMMIT) is required"))?;

    let run = read_json(&args.current)
        .with_context(|| format!("failed to read current: {}", args.current.display()))?;
    let auth = atlassian_auth(args.bitbucket_user.as_deref(), token);

    let url = if bitbucket_is_cloud(base, args.workspace.as_deref()) {
        let ws = args.workspace.as_deref().ok_or_else(|| {
            anyhow::anyhow!("--workspace (or SLOC_BB_WORKSPACE) is required for Bitbucket Cloud")
        })?;
        format!(
            "{base}/2.0/repositories/{ws}/{}/commit/{commit}/statuses/build",
            args.repo
        )
    } else {
        // Server/DC build-status is keyed solely by commit SHA.
        format!("{base}/rest/build-status/1.0/commits/{commit}")
    };

    // Bitbucket requires a non-empty target URL on a build status.
    let target_url = args
        .report_url
        .as_deref()
        .unwrap_or("https://github.com/oxide-sloc/oxide-sloc");
    let payload = serde_json::json!({
        "state": args.state.as_token(),
        "key": args.key,
        "name": "oxide-sloc SLOC",
        "url": target_url,
        "description": atlassian::summary_oneline(&run),
    });

    atlassian_ssrf_check(&url, args.allow_private_net)?;

    if args.dry_run {
        println!("bitbucket-status: DRY-RUN POST {url}");
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        return Ok(());
    }

    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Authorization", &auth)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("Bitbucket API POST to {url} failed"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("Bitbucket API returned HTTP {status}: {text}");
    }

    println!(
        "bitbucket-status: reported {} for commit {commit}",
        args.state.as_token()
    );
    Ok(())
}

// ── git-scan handler ──────────────────────────────────────────────────────────

/// Apply the CLI `--allow-local` / `--local-root` flags to the environment `sloc-git` reads.
/// An explicit env var always wins (values are only set when unset).
fn apply_local_gate(allow_local: bool, local_root: Option<&Path>) {
    if allow_local && std::env::var_os("SLOC_GIT_ALLOW_LOCAL").is_none() {
        // SAFETY: set at CLI command entry before any git op or worker task is spawned.
        unsafe { std::env::set_var("SLOC_GIT_ALLOW_LOCAL", "1") };
    }
    if let Some(root) = local_root
        && std::env::var_os("SLOC_GIT_LOCAL_ROOT").is_none()
    {
        // SAFETY: see above.
        unsafe { std::env::set_var("SLOC_GIT_LOCAL_ROOT", root) };
    }
}

async fn run_git_scan(args: GitScanArgs) -> Result<()> {
    apply_local_gate(args.allow_local, args.local_root.as_deref());
    let clones_dir = resolve_clones_dir(args.clones_dir.as_deref())?;
    let quiet = args.quiet;

    if !quiet {
        eprintln!("Cloning / fetching {}…", args.repo);
    }
    let dest = git_clone_path(&args.repo, &clones_dir);
    clone_or_fetch(&args.repo, &dest)?;

    let wt_path = clones_dir.join(format!("wt-cli-{}", uuid_simple()));
    create_worktree(&dest, &args.git_ref, &wt_path)?;

    let config = build_git_scan_config(&wt_path);
    if !quiet {
        eprintln!("Scanning {} at {}…", args.repo, args.git_ref);
    }
    let run_result =
        tokio::task::spawn_blocking(move || analyze(&config, "git-scan", None, None)).await;
    let _ = destroy_worktree(&dest, &wt_path);
    let run = run_result.context("analysis task failed")??;

    if !quiet {
        print_summary(&run, false, args.plain);
    }
    write_git_scan_outputs(
        &run,
        args.json_out.as_deref(),
        args.html_out.as_deref(),
        args.csv_out.as_deref(),
        quiet,
    )?;
    Ok(())
}

fn build_git_scan_config(path: &Path) -> AppConfig {
    let mut config = AppConfig::default();
    config.discovery.root_paths = vec![path.to_path_buf()];
    config
}

fn write_git_scan_outputs(
    run: &AnalysisRun,
    json_out: Option<&Path>,
    html_out: Option<&Path>,
    csv_out: Option<&Path>,
    quiet: bool,
) -> Result<()> {
    if let Some(p) = json_out {
        write_json(run, p)?;
        log_written(p, quiet);
    }
    if let Some(p) = html_out {
        write_html(run, p)?;
        log_written(p, quiet);
    }
    if let Some(p) = csv_out {
        write_csv(run, p)?;
        log_written(p, quiet);
    }
    Ok(())
}

// ── git-compare handler ───────────────────────────────────────────────────────

// Args are matched by the dispatch pattern; taking ownership is idiomatic for handler functions.
#[allow(clippy::needless_pass_by_value)]
fn run_git_compare(args: GitCompareArgs) -> Result<()> {
    apply_local_gate(args.allow_local, args.local_root.as_deref());
    let clones_dir = resolve_clones_dir(args.clones_dir.as_deref())?;
    let quiet = args.quiet;
    let dest = git_clone_path(&args.repo, &clones_dir);
    clone_or_fetch(&args.repo, &dest)?;

    let baseline_run = scan_at_ref(&dest, &args.baseline_ref, &clones_dir, quiet)?;
    let current_run = scan_at_ref(&dest, &args.current_ref, &clones_dir, quiet)?;

    let comparison = compute_delta(&baseline_run, &current_run);
    if !quiet {
        print_diff_summary(&comparison, args.plain);
    }
    write_compare_outputs(
        &comparison,
        args.json_out.as_deref(),
        args.csv_out.as_deref(),
        quiet,
    )?;
    Ok(())
}

fn scan_at_ref(dest: &Path, ref_name: &str, clones_dir: &Path, quiet: bool) -> Result<AnalysisRun> {
    let wt = clones_dir.join(format!("wt-cli-{}", uuid_simple()));
    create_worktree(dest, ref_name, &wt)?;
    if !quiet {
        eprintln!("Scanning ref {ref_name}…");
    }
    let config = build_git_scan_config(&wt);
    let run = analyze(&config, "git-compare", None, None)?;
    let _ = destroy_worktree(dest, &wt);
    Ok(run)
}

fn write_compare_outputs(
    cmp: &ScanComparison,
    json_out: Option<&Path>,
    csv_out: Option<&Path>,
    quiet: bool,
) -> Result<()> {
    if let Some(p) = json_out {
        let json = serde_json::to_string_pretty(cmp)?;
        std::fs::write(p, json)?;
        log_written(p, quiet);
    }
    if let Some(p) = csv_out {
        write_diff_csv(cmp, p)?;
        log_written(p, quiet);
    }
    Ok(())
}

// ── watch handler ─────────────────────────────────────────────────────────────

async fn run_watch(args: WatchArgs) -> Result<()> {
    apply_local_gate(args.allow_local, args.local_root.as_deref());
    let clones_dir = resolve_clones_dir(args.clones_dir.as_deref())?;
    let quiet = args.quiet;
    let interval = args.interval.max(60);

    if !quiet {
        eprintln!(
            "Watching {} ({}) - polling every {}s. Ctrl-C to stop.",
            args.repo, args.branch, interval
        );
    }
    let dest = git_clone_path(&args.repo, &clones_dir);
    clone_or_fetch(&args.repo, &dest)?;

    let mut last_sha = get_sha(&dest, &format!("origin/{}", args.branch)).unwrap_or_default();

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(interval)).await;

        clone_or_fetch(&args.repo, &dest)?;
        let sha = match get_sha(&dest, &format!("origin/{}", args.branch)) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[watch] resolve failed: {e}");
                continue;
            }
        };

        if sha == last_sha {
            continue;
        }
        last_sha.clone_from(&sha);
        if !quiet {
            eprintln!("[watch] new commit {sha} - scanning…");
        }
        run_watch_scan(&dest, &sha, &clones_dir, args.output_dir.as_deref(), quiet);
    }
}

fn run_watch_scan(
    dest: &Path,
    sha: &str,
    clones_dir: &Path,
    output_dir: Option<&Path>,
    quiet: bool,
) {
    let wt = clones_dir.join(format!("wt-watch-{}", uuid_simple()));
    if let Err(e) = create_worktree(dest, sha, &wt) {
        eprintln!("[watch] worktree error: {e}");
        return;
    }
    let config = build_git_scan_config(&wt);
    match analyze(&config, "watch", None, None) {
        Ok(run) => {
            if !quiet {
                print_summary(&run, false, false);
            }
            write_watch_output(&run, output_dir, sha, quiet);
        }
        Err(e) => eprintln!("[watch] scan error: {e:#}"),
    }
    let _ = destroy_worktree(dest, &wt);
}

fn write_watch_output(run: &AnalysisRun, output_dir: Option<&Path>, sha: &str, quiet: bool) {
    let Some(dir) = output_dir else { return };
    let path = dir.join(format!("{}.json", &sha[..sha.len().min(8)]));
    match write_json(run, &path) {
        Err(e) => {
            eprintln!("[watch] write failed: {e}");
        }
        _ => {
            log_written(&path, quiet);
        }
    }
}

// ── prune ───────────────────────────────────────────────────────────────────────

/// Human-readable byte size (e.g. `1.4 GB`). Binary units to match disk tooling.
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    #[allow(clippy::cast_precision_loss)]
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Collect the audit-log file and its rotated generations for the `--logs` sweep.
fn audit_log_targets() -> Vec<PathBuf> {
    let Some(raw) = std::env::var("SLOC_AUDIT_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
    else {
        return Vec::new();
    };
    let base = PathBuf::from(raw);
    let mut targets = rotated_log_paths(&base);
    if base.exists() {
        targets.insert(0, base);
    }
    targets
}

/// `oxide-sloc prune` - operator-driven disk reclamation. No server, no login:
/// the local shell is the authority. Dry-run unless `--yes` is given.
fn run_prune(args: &PruneArgs) -> Result<()> {
    let c = color_enabled();
    let output_root = resolve_output_root(args.output_dir.as_ref().and_then(|p| p.to_str()));
    let registry_path = resolve_registry_path(&output_root);
    let mut registry = ScanRegistry::load(&registry_path);

    let plan = plan_run_prune(&registry, args.older_than, args.keep_last);
    let no_rules = args.older_than.is_none() && args.keep_last.is_none() && !args.logs;

    // Gather log targets (bytes) up front so the summary is accurate in dry-run too.
    let log_targets = if args.logs {
        audit_log_targets()
    } else {
        Vec::new()
    };
    let log_bytes: u64 = log_targets
        .iter()
        .map(|p| std::fs::metadata(p).map_or(0, |m| m.len()))
        .sum();

    if args.json {
        return emit_prune_json(
            args,
            &output_root,
            &plan,
            &log_targets,
            log_bytes,
            &mut registry,
        );
    }

    if no_rules {
        eprintln!(
            "Nothing to do. Specify at least one rule: {}, {}, or {}.",
            paint!(c, "1;36", "--older-than <DAYS>"),
            paint!(c, "1;36", "--keep-last <N>"),
            paint!(c, "1;36", "--logs")
        );
        eprintln!(
            "Add {} to perform the deletion.",
            paint!(c, "1;33", "--yes")
        );
        return Ok(());
    }

    println!(
        "{} {}",
        paint!(c, "1", "Prune target:"),
        output_root.display()
    );

    print_prune_plan(c, &plan);
    if args.logs {
        print_log_sweep(c, &log_targets, log_bytes);
    }

    let total = plan.total_bytes + log_bytes;

    // ── Dry-run vs execute ──────────────────────────────────────────────────────
    if !args.yes {
        println!(
            "\n{} - nothing was deleted. Re-run with {} to reclaim {}.",
            paint!(c, "1;33", "DRY RUN"),
            paint!(c, "1;33", "--yes"),
            paint!(c, "1;32", &human_bytes(total))
        );
        return Ok(());
    }

    let report = execute_run_prune(&mut registry, &plan, &output_root);
    if !plan.is_empty() {
        registry
            .save(&registry_path)
            .context("failed to update registry after prune")?;
    }

    let mut freed = report.bytes_freed;
    if args.logs {
        freed += remove_log_targets(&log_targets);
    }

    for (path, err) in &report.failures {
        eprintln!("{} could not remove {path}: {err}", paint!(c, "1;31", "!"));
    }

    println!(
        "\n{} Removed {} run(s){}; reclaimed {}.",
        paint!(c, "1;32", "✓"),
        report.deleted_runs,
        if args.logs {
            format!(" and {} log file(s)", log_targets.len())
        } else {
            String::new()
        },
        paint!(c, "1;32", &human_bytes(freed))
    );
    Ok(())
}

/// Print the run-artifact prune plan (or a "nothing matched" line).
fn print_prune_plan(c: bool, plan: &sloc_core::PrunePlan) {
    if plan.is_empty() {
        println!("  No scan runs match the retention rules.");
        return;
    }
    println!(
        "  {} scan run(s), {} to reclaim:",
        paint!(c, "1", &plan.runs.len().to_string()),
        paint!(c, "1;32", &human_bytes(plan.total_bytes))
    );
    for r in &plan.runs {
        println!(
            "    {}  {}  {}  {}",
            paint!(c, "2", &r.timestamp_utc.format("%Y-%m-%d").to_string()),
            r.run_id,
            paint!(c, "2", &r.project_label),
            human_bytes(r.bytes)
        );
    }
}

/// Print the audit-log sweep section (or a "nothing to remove" line).
fn print_log_sweep(c: bool, log_targets: &[PathBuf], log_bytes: u64) {
    if log_targets.is_empty() {
        println!("  No audit log to remove ($SLOC_AUDIT_LOG unset or empty).");
        return;
    }
    println!(
        "  {} log file(s), {} to reclaim:",
        paint!(c, "1", &log_targets.len().to_string()),
        paint!(c, "1;32", &human_bytes(log_bytes))
    );
    for p in log_targets {
        println!("    {}", p.display());
    }
}

/// Delete the given log files, returning the total bytes removed.
fn remove_log_targets(targets: &[PathBuf]) -> u64 {
    let mut freed = 0;
    for p in targets {
        let sz = std::fs::metadata(p).map_or(0, |m| m.len());
        if std::fs::remove_file(p).is_ok() {
            freed += sz;
        }
    }
    freed
}

/// JSON output path for `prune --json`. Executes when `--yes`, otherwise reports
/// the plan only.
fn emit_prune_json(
    args: &PruneArgs,
    output_root: &Path,
    plan: &sloc_core::PrunePlan,
    log_targets: &[PathBuf],
    log_bytes: u64,
    registry: &mut ScanRegistry,
) -> Result<()> {
    let runs: Vec<_> = plan
        .runs
        .iter()
        .map(|r| {
            serde_json::json!({
                "run_id": r.run_id,
                "project": r.project_label,
                "timestamp_utc": r.timestamp_utc,
                "bytes": r.bytes,
            })
        })
        .collect();

    let mut freed = 0u64;
    let mut deleted = 0usize;
    if args.yes {
        let registry_path = resolve_registry_path(output_root);
        let report = execute_run_prune(registry, plan, output_root);
        if !plan.is_empty() {
            registry.save(&registry_path)?;
        }
        deleted = report.deleted_runs;
        freed = report.bytes_freed;
        if args.logs {
            freed += remove_log_targets(log_targets);
        }
    }

    let out = serde_json::json!({
        "output_root": output_root.display().to_string(),
        "dry_run": !args.yes,
        "runs_planned": runs,
        "run_bytes": plan.total_bytes,
        "log_files": log_targets.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "log_bytes": log_bytes,
        "deleted_runs": deleted,
        "bytes_freed": if args.yes { freed } else { plan.total_bytes + log_bytes },
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

// ── git helpers ───────────────────────────────────────────────────────────────

fn resolve_clones_dir(override_path: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = override_path {
        return Ok(p.to_path_buf());
    }
    if let Some(v) = std::env::var("SLOC_GIT_CLONES_DIR")
        .ok()
        .filter(|v| !v.is_empty())
    {
        return Ok(PathBuf::from(v));
    }
    // Default to a PER-USER cache, not a single shared /tmp path. The old default
    // (temp_dir()/sloc-git-clones) was one world-accessible directory shared by
    // every user on the host: a second user collided on it (EACCES on reuse of the
    // URL-keyed subdir), and - worse - any local user could pre-create that subdir
    // and seed content another user would then clone-into and scan. Scope the cache
    // to the current user and lock it to 0700.
    let dir = default_clones_dir();
    ensure_private_clones_dir(&dir)?;
    Ok(dir)
}

/// Per-user default clone-cache directory. Honors `XDG_CACHE_HOME` on Unix,
/// otherwise a uid- (or username-) suffixed path under the system temp dir. On
/// Windows the system temp dir is already per-user, so no suffix is needed.
fn default_clones_dir() -> PathBuf {
    #[cfg(unix)]
    {
        if let Some(xdg) = std::env::var("XDG_CACHE_HOME")
            .ok()
            .filter(|v| !v.is_empty())
        {
            return PathBuf::from(xdg).join("oxide-sloc").join("git-clones");
        }
        let who = current_uid()
            .map(|u| u.to_string())
            .or_else(|| std::env::var("USER").ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "user".to_owned());
        std::env::temp_dir().join(format!("sloc-git-clones-{who}"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("sloc-git-clones")
    }
}

/// Current effective uid. std has no `getuid()`, so read it back off a file we
/// just created (owned by our euid) - dependency-free and correct under rootless
/// uid remaps. `None` if the probe could not be created.
#[cfg(unix)]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    let probe = std::env::temp_dir().join(format!("sloc-uid-probe-{}", std::process::id()));
    std::fs::File::create(&probe).ok()?;
    let uid = std::fs::metadata(&probe).ok().map(|m| m.uid());
    let _ = std::fs::remove_file(&probe);
    uid
}

/// Create the default clone cache privately (0700) or, if it already exists,
/// verify the current user owns it - refusing to reuse a directory another user
/// (potentially an attacker) pre-created and seeded.
#[cfg(unix)]
fn ensure_private_clones_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
    if let Ok(meta) = std::fs::metadata(dir) {
        if let Some(uid) = current_uid()
            && meta.uid() != uid
        {
            anyhow::bail!(
                "clone cache {} is owned by another user (uid {}, expected {}); refusing to \
                 reuse it. Set SLOC_GIT_CLONES_DIR to a private path.",
                dir.display(),
                meta.uid(),
                uid
            );
        }
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_clones_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    Ok(())
}

fn git_clone_path(repo_url: &str, clones_dir: &Path) -> PathBuf {
    let safe: String = repo_url
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    clones_dir.join(safe)
}

fn uuid_simple() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[cfg(test)]
mod dispatch_tests {
    use super::{Cli, Commands, resolve_command};
    use clap::Parser;
    use std::path::PathBuf;

    fn parse(argv: &[&str]) -> Cli {
        Cli::try_parse_from(argv).expect("args parse")
    }

    #[test]
    fn bare_invocation_starts_the_web_ui() {
        let cli = parse(&["oxide-sloc"]);
        assert!(
            matches!(resolve_command(cli.command, cli.paths), Commands::Serve(_)),
            "`oxide-sloc` with no args must default to serve"
        );
    }

    #[test]
    fn a_positional_path_is_shorthand_for_analyze() {
        let cli = parse(&["oxide-sloc", "."]);
        match resolve_command(cli.command, cli.paths) {
            Commands::Analyze(args) => {
                assert_eq!(args.paths, vec![PathBuf::from(".")]);
            }
            other => panic!("`oxide-sloc .` must analyze, got {other:?}"),
        }
    }

    #[test]
    fn multiple_positional_paths_all_reach_analyze() {
        let cli = parse(&["oxide-sloc", "src", "tests"]);
        match resolve_command(cli.command, cli.paths) {
            Commands::Analyze(args) => {
                assert_eq!(
                    args.paths,
                    vec![PathBuf::from("src"), PathBuf::from("tests")]
                );
            }
            other => panic!("expected analyze, got {other:?}"),
        }
    }

    #[test]
    fn an_explicit_subcommand_still_wins() {
        let cli = parse(&["oxide-sloc", "serve"]);
        assert!(matches!(
            resolve_command(cli.command, cli.paths),
            Commands::Serve(_)
        ));
    }
}

#[cfg(test)]
mod all_formats_tests {
    use super::{AnalyzeArgs, Cli, Commands, expand_all_formats};
    use clap::Parser;

    fn parse_analyze(argv: &[&str]) -> AnalyzeArgs {
        match Cli::try_parse_from(argv).expect("args parse").command {
            Some(Commands::Analyze(a)) => *a,
            other => panic!("expected analyze subcommand, got {other:?}"),
        }
    }

    #[test]
    fn all_formats_fills_the_six_canonical_paths() {
        let dir = std::env::temp_dir().join("oxide_sloc_all_fmt_test");
        let dir_s = dir.to_str().unwrap();
        let mut args = parse_analyze(&[
            "oxide-sloc",
            "analyze",
            ".",
            "--all-formats",
            "--out-dir",
            dir_s,
        ]);
        expand_all_formats(&mut args).expect("expand");
        assert_eq!(args.json_out.unwrap(), dir.join("result.json"));
        assert_eq!(args.html_out.unwrap(), dir.join("report.html"));
        assert_eq!(args.pdf_out.unwrap(), dir.join("report.pdf"));
        assert_eq!(args.csv_out.unwrap(), dir.join("report.csv"));
        assert_eq!(args.xlsx_out.unwrap(), dir.join("report.xlsx"));
        assert_eq!(args.scan_config_out.unwrap(), dir.join("scan-config.json"));
    }

    #[test]
    fn explicit_path_wins_over_all_formats_default() {
        let dir = std::env::temp_dir().join("oxide_sloc_all_fmt_test2");
        let dir_s = dir.to_str().unwrap();
        let mut args = parse_analyze(&[
            "oxide-sloc",
            "analyze",
            ".",
            "--all-formats",
            "--out-dir",
            dir_s,
            "--json-out",
            "custom/run.json",
        ]);
        expand_all_formats(&mut args).expect("expand");
        // Explicit --json-out is preserved; the rest are still derived.
        assert_eq!(
            args.json_out.unwrap(),
            std::path::PathBuf::from("custom/run.json")
        );
        assert_eq!(args.csv_out.unwrap(), dir.join("report.csv"));
    }

    #[test]
    fn no_all_formats_is_a_noop() {
        let mut args = parse_analyze(&["oxide-sloc", "analyze", "."]);
        expand_all_formats(&mut args).expect("expand");
        assert!(args.json_out.is_none());
        assert!(args.csv_out.is_none());
    }

    #[test]
    fn all_formats_without_out_dir_is_rejected_at_parse_time() {
        let err = Cli::try_parse_from(["oxide-sloc", "analyze", ".", "--all-formats"]);
        assert!(err.is_err(), "--all-formats must require --out-dir");
    }

    #[test]
    fn ci_bundle_requires_out_dir() {
        let err = Cli::try_parse_from(["oxide-sloc", "analyze", ".", "--ci-bundle"]);
        assert!(err.is_err(), "--ci-bundle must require --out-dir");
        let ok = Cli::try_parse_from([
            "oxide-sloc",
            "analyze",
            ".",
            "--ci-bundle",
            "--out-dir",
            "o",
        ]);
        assert!(ok.is_ok(), "--ci-bundle with --out-dir must parse");
    }
}

#[cfg(test)]
mod report_title_precedence_tests {
    use super::{AnalyzeArgs, Cli, Commands, resolve_analyze_config};
    use clap::Parser;

    fn parse_analyze(argv: &[&str]) -> AnalyzeArgs {
        match Cli::try_parse_from(argv).expect("args parse").command {
            Some(Commands::Analyze(a)) => *a,
            other => panic!("expected analyze subcommand, got {other:?}"),
        }
    }

    /// A CLI `--report-title` must survive a `--profile` whose reporting section sets its own
    /// title: CLI args override both the profile and the base TOML.
    #[test]
    fn cli_report_title_overrides_profile() {
        let dir = std::env::temp_dir().join(format!("oxide_sloc_title_{}", super::uuid_simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("sloc.toml");
        std::fs::write(
            &cfg_path,
            "[reporting]\nreport_title = \"Base Title\"\n\n\
             [profiles.ci]\n[profiles.ci.reporting]\nreport_title = \"Profile Title\"\n",
        )
        .unwrap();
        let cfg_s = cfg_path.to_str().unwrap();
        let args = parse_analyze(&[
            "oxide-sloc",
            "analyze",
            ".",
            "--config",
            cfg_s,
            "--profile",
            "ci",
            "--report-title",
            "CLI Title",
        ]);
        let resolved = resolve_analyze_config(&args).expect("resolve");
        assert_eq!(resolved.reporting.report_title, "CLI Title");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Without a CLI title, the selected profile's title replaces the base TOML's.
    #[test]
    fn profile_title_applies_when_no_cli_title() {
        let dir = std::env::temp_dir().join(format!("oxide_sloc_title2_{}", super::uuid_simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("sloc.toml");
        std::fs::write(
            &cfg_path,
            "[reporting]\nreport_title = \"Base Title\"\n\n\
             [profiles.ci]\n[profiles.ci.reporting]\nreport_title = \"Profile Title\"\n",
        )
        .unwrap();
        let cfg_s = cfg_path.to_str().unwrap();
        let args = parse_analyze(&[
            "oxide-sloc",
            "analyze",
            ".",
            "--config",
            cfg_s,
            "--profile",
            "ci",
        ]);
        let resolved = resolve_analyze_config(&args).expect("resolve");
        assert_eq!(resolved.reporting.report_title, "Profile Title");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod truncate_tests {
    use super::truncate;

    #[test]
    fn truncate_handles_zero_width() {
        assert_eq!(truncate("hello", 0), "");
    }

    #[test]
    fn truncate_preserves_utf8_boundaries() {
        assert_eq!(truncate("héllo", 4), "hél…");
    }
}

#[cfg(test)]
mod atlassian_and_summary_tests {
    use super::*;

    /// A small but complete `AnalysisRun` fixture (two languages, three authors incl. one with a
    /// long name to exercise truncation) used to drive the pure summary/PR-comment renderers.
    fn sample_run() -> AnalysisRun {
        let json = serde_json::json!({
            "tool": {"name":"oxide-sloc","version":"0.0.0","run_id":"t","timestamp_utc":"2026-01-01T00:00:00Z"},
            "environment": {"operating_system":"x","architecture":"x86_64","runtime_mode":"cli","initiator_username":"u","initiator_hostname":"h"},
            "effective_configuration": {},
            "input_roots": ["/tmp/myrepo"],
            "summary_totals": {"files_considered":3,"files_analyzed":3,"files_skipped":0,"total_physical_lines":1000,"code_lines":1234,"comment_lines":200,"blank_lines":66,"mixed_lines_separate":0},
            "totals_by_language": [
                {"language":"rust","files":2,"total_physical_lines":800,"code_lines":700,"comment_lines":80,"blank_lines":20,"mixed_lines_separate":0},
                {"language":"python","files":1,"total_physical_lines":200,"code_lines":160,"comment_lines":30,"blank_lines":10,"mixed_lines_separate":0}
            ],
            "per_file_records": [],
            "skipped_file_records": [],
            "warnings": [],
            "authors": [
                {"id":0,"canonical_name":"A Contributor With A Very Long Display Name Indeed","canonical_email":"long@example.com","aliases":[],
                 "counts":{"code_lines":900,"comment_lines":100,"blank_lines":40,"total_lines":1040}},
                {"id":1,"canonical_name":"Other Dev","canonical_email":"other@example.com","aliases":[],
                 "counts":{"code_lines":334,"comment_lines":100,"blank_lines":26,"total_lines":460}}
            ]
        });
        serde_json::from_value(json).expect("sample run deserializes")
    }

    #[test]
    fn pr_comment_body_without_delta_includes_summary_and_languages() {
        let run = sample_run();
        let body = build_pr_comment_body(&run, None, Some("https://reports.example/r/1"));
        assert!(body.contains("## SLOC Report"));
        assert!(body.contains("| Code lines | 1,234 |"));
        assert!(body.contains("Language breakdown"));
        assert!(body.contains("Rust"));
        assert!(body.contains("[View full report](https://reports.example/r/1)"));
        assert!(!body.contains("Changes vs. Target Branch"));
    }

    #[test]
    fn pr_comment_body_with_delta_renders_change_section() {
        let base = sample_run();
        let current = sample_run();
        let cmp = compute_delta(&base, &current);
        let body = build_pr_comment_body(&current, Some(&cmp), None);
        assert!(body.contains("Changes vs. Target Branch"));
        assert!(body.contains("| Code Δ |"));
        assert!(!body.contains("View full report"));
    }

    #[test]
    fn fmt_thousands_groups_digits() {
        assert_eq!(fmt_thousands(0), "0");
        assert_eq!(fmt_thousands(999), "999");
        assert_eq!(fmt_thousands(1000), "1,000");
        assert_eq!(fmt_thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn validate_webhook_url_enforces_https_unless_opted_out() {
        assert!(validate_webhook_url("https://api.github.com/x", false).is_ok());
        assert!(validate_webhook_url("http://example.com/x", false).is_err());
        // The opt-in flag bypasses both the HTTPS and private-net checks.
        assert!(validate_webhook_url("http://127.0.0.1/x", true).is_ok());
        assert!(validate_webhook_url("not a url", false).is_err());
    }

    #[test]
    fn percent_encode_matches_form_urlencoding() {
        assert_eq!(percent_encode("a b"), "a+b");
        assert_eq!(percent_encode("A-Za-z0-9-_.~"), "A-Za-z0-9-_.~");
        assert_eq!(percent_encode("k&v=?/"), "k%26v%3D%3F%2F");
    }

    #[test]
    fn confluence_auth_basic_vs_bearer() {
        assert_eq!(build_confluence_auth(None, "tok"), "Bearer tok");
        assert_eq!(build_confluence_auth(Some(""), "tok"), "Bearer tok");
        assert_eq!(build_confluence_auth(Some("me"), "tok"), "Basic bWU6dG9r");
    }

    #[test]
    fn bitbucket_cloud_detection() {
        assert!(bitbucket_is_cloud("https://api.bitbucket.org", None));
        assert!(bitbucket_is_cloud(
            "https://bitbucket.mycorp.com",
            Some("ws")
        ));
        assert!(!bitbucket_is_cloud("https://bitbucket.mycorp.com", None));
    }

    #[test]
    fn line_pct_handles_zero_denominator() {
        assert_eq!(line_pct(0, 0), 0.0);
        assert!((line_pct(1, 2) - 50.0).abs() < 1e-9);
    }

    #[test]
    fn fmt_delta_signs_values() {
        assert_eq!(fmt_delta(false, 5), "+5");
        assert_eq!(fmt_delta(false, -3), "-3");
        assert_eq!(fmt_delta(false, 0), "0");
        // Colourised variants just need to run for coverage.
        let _ = fmt_delta(true, 5);
        let _ = fmt_delta(true, -3);
    }

    #[test]
    fn validate_lists_flag_missing_paths_and_bad_globs() {
        let missing = validate_path_list(&[std::path::PathBuf::from("/no/such/xyzzy-42")], "root");
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("does not exist"));
        let bad = validate_glob_list(&["[".to_string()], "include");
        assert_eq!(bad.len(), 1);
        assert!(bad[0].contains("invalid glob"));
        // Valid inputs produce no findings.
        assert!(validate_glob_list(&["**/*.rs".to_string()], "include").is_empty());
    }

    #[test]
    fn print_ownership_table_renders_for_authored_run() {
        // Exercises the terminal ownership renderer, incl. the long-name truncation branch.
        let run = sample_run();
        print_ownership_table(&run, false);
        print_ownership_table(&run, true);
    }
}
