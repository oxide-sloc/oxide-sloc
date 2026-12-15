// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nima Shafie <nimzshafie@gmail.com>
#![allow(clippy::multiple_crate_versions)]

pub mod baseline;
pub mod batch;
pub mod coverage;
pub mod delta;
pub mod history;
pub mod maintenance;
pub mod pathsafe;
pub use baseline::{BaselineEntry, BaselineStore, check_against_baseline, resolve_baselines_path};
pub use batch::{BatchEntry, BatchIndex, BatchItemResult, parse_batch_manifest, parse_batch_text};
pub use coverage::{FileCoverage, aggregate_line_coverage, lookup_coverage, parse_lcov};
pub use delta::{
    FileChangeStatus, FileDelta, MultiFileDelta, MultiScanComparison, MultiScanPoint,
    ScanComparison, SummaryDelta, compute_delta, compute_multi_delta,
};
pub use history::{
    CleanupPolicy, CleanupPolicyStore, RegistryEntry, ScanRegistry, ScanSummarySnapshot,
    WatchedDirsStore,
};
pub use maintenance::{
    PrunePlan, PruneReport, PrunedRun, copy_tree, dir_size_bytes, execute_run_prune,
    plan_run_prune, resolve_output_root, resolve_registry_path, rotate_log, rotated_log_paths,
    run_output_dir,
};
pub use pathsafe::reject_traversal;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use encoding_rs::{UTF_16BE, UTF_16LE, WINDOWS_1252};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use sloc_config::{
    AppConfig, BinaryFileBehavior, BlankInBlockCommentPolicy, ContinuationLinePolicy,
    FailureBehavior, MixedLinePolicy,
};
use sloc_languages::style::IndentStyle;
use sloc_languages::{
    AnalysisOptions, Language, LineCategory, ParseMode, RawLineCounts, StyleAnalysis,
    StyleLangScope, analyze_text, classify_physical_lines, detect_language, supported_languages,
};

// ── Detection sample sizes and thresholds ────────────────────────────────────

/// Maximum number of worker threads used for parallel file analysis.
const MAX_ANALYSIS_THREADS: usize = 16;
/// Fallback thread count when `available_parallelism` is unavailable.
const DEFAULT_ANALYSIS_THREADS: usize = 4;
/// Byte sample used to detect `@generated` markers.
const GENERATED_SAMPLE_BYTES: usize = 1024;
/// Byte sample used to detect minified files via line-length heuristic.
const MINIFIED_SAMPLE_BYTES: usize = 4096;
/// Longest line length above which a file is considered minified.
const MINIFIED_LINE_THRESHOLD: usize = 2000;
/// Byte sample used to detect binary files via null-byte scan.
const BINARY_SAMPLE_BYTES: usize = 8192;

/// Atomics shared between `analyze()` and the caller so the caller can poll scan progress.
pub struct ProgressCounters {
    /// Number of candidate files processed so far (incremented per file, across all threads).
    pub files_done: Arc<AtomicUsize>,
    /// Total candidate files discovered (set before parallel analysis begins).
    pub files_total: Arc<AtomicUsize>,
    /// Current high-level phase label, shared with the web poll endpoint so the UI can show which
    /// stage the scan is in. Set by `analyze()` when it enters the long per-file `git blame`
    /// attribution pass — otherwise the caller looks frozen after file counting finishes. Optional
    /// so non-web callers can leave it out.
    pub phase: Option<Arc<std::sync::Mutex<String>>>,
    /// Files blamed so far during the authorship-attribution pass. Tracked separately from
    /// `files_done` (the discovery/analysis pass) because the two passes overlap the same files but
    /// run at very different speeds.
    pub attrib_done: Arc<AtomicUsize>,
    /// Total files to blame during attribution — 0 until the pass starts, and it stays 0 when
    /// attribution is disabled or the scanned path is not a git repository.
    pub attrib_total: Arc<AtomicUsize>,
}

/// Three-way outcome for metadata-level policy checks.
enum MetadataPolicyOutcome {
    /// Skip this file — include the record in output.
    Skip(Box<FileRecord>),
    /// Exclude this file entirely — no record in output (include-glob miss).
    Exclude,
    /// Continue to content checks.
    Continue,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    AnalyzedExact,
    AnalyzedBestEffort,
    SkippedBinary,
    SkippedDecodeError,
    SkippedUnsupported,
    SkippedByPolicy,
    ErrorInternal,
}

/// COCOMO I (Basic) project mode — determines the a/b/c/d exponent coefficients.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CocomoMode {
    /// Small team, familiar domain. Effort = 2.4 × KSLOC^1.05.
    #[default]
    Organic,
    /// Mixed constraints. Effort = 3.0 × KSLOC^1.12.
    SemiDetached,
    /// Tight hardware/OS constraints. Effort = 3.6 × KSLOC^1.20.
    Embedded,
}

/// COCOMO I (Basic) cost-estimation result derived from total code SLOC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CocomoEstimate {
    pub mode: CocomoMode,
    /// Input: code lines in thousands (KSLOC).
    pub ksloc: f64,
    /// Estimated development effort in person-months.
    pub effort_person_months: f64,
    /// Estimated schedule duration in months.
    pub duration_months: f64,
    /// Average team size (effort ÷ duration).
    pub avg_staff: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EffectiveCounts {
    pub code_lines: u64,
    pub comment_lines: u64,
    pub blank_lines: u64,
    pub mixed_lines_separate: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolMetadata {
    pub name: String,
    pub version: String,
    pub run_id: String,
    pub timestamp_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentMetadata {
    pub operating_system: String,
    pub architecture: String,
    pub runtime_mode: String,
    pub initiator_username: String,
    pub initiator_hostname: String,
    /// CI system name when the scan runs inside a known CI environment (Jenkins,
    /// GitHub Actions, GitLab CI, …). `None` for interactive / local runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SummaryTotals {
    pub files_considered: u64,
    pub files_analyzed: u64,
    pub files_skipped: u64,
    pub total_physical_lines: u64,
    pub code_lines: u64,
    pub comment_lines: u64,
    pub blank_lines: u64,
    pub mixed_lines_separate: u64,
    #[serde(default)]
    pub functions: u64,
    #[serde(default)]
    pub classes: u64,
    #[serde(default)]
    pub variables: u64,
    /// C/C++ variable-scope breakdown (member/local/global) and object-like macro constants.
    #[serde(default)]
    pub variables_member: u64,
    #[serde(default)]
    pub variables_local: u64,
    #[serde(default)]
    pub variables_global: u64,
    #[serde(default)]
    pub macro_definitions: u64,
    #[serde(default)]
    pub imports: u64,
    #[serde(default)]
    pub test_count: u64,
    /// Lexically detected test assertion call lines across all analyzed files.
    #[serde(default)]
    pub test_assertion_count: u64,
    /// Lexically detected test suite / fixture / group declaration lines across all analyzed files.
    #[serde(default)]
    pub test_suite_count: u64,
    /// Aggregated from LCOV data when provided.
    #[serde(default)]
    pub coverage_lines_found: u64,
    #[serde(default)]
    pub coverage_lines_hit: u64,
    #[serde(default)]
    pub coverage_functions_found: u64,
    #[serde(default)]
    pub coverage_functions_hit: u64,
    #[serde(default)]
    pub coverage_branches_found: u64,
    #[serde(default)]
    pub coverage_branches_hit: u64,
    /// Sum of per-file cyclomatic complexity scores across all analyzed files.
    #[serde(default)]
    pub cyclomatic_complexity: u64,
    /// Total logical SLOC across files that support it; `None` if no files produced LSLOC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsloc: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanguageSummary {
    pub language: Language,
    pub files: u64,
    pub total_physical_lines: u64,
    pub code_lines: u64,
    pub comment_lines: u64,
    pub blank_lines: u64,
    pub mixed_lines_separate: u64,
    #[serde(default)]
    pub functions: u64,
    #[serde(default)]
    pub classes: u64,
    #[serde(default)]
    pub variables: u64,
    /// C/C++ variable-scope breakdown (member/local/global) and object-like macro constants.
    #[serde(default)]
    pub variables_member: u64,
    #[serde(default)]
    pub variables_local: u64,
    #[serde(default)]
    pub variables_global: u64,
    #[serde(default)]
    pub macro_definitions: u64,
    #[serde(default)]
    pub imports: u64,
    #[serde(default)]
    pub test_count: u64,
    #[serde(default)]
    pub test_assertion_count: u64,
    #[serde(default)]
    pub test_suite_count: u64,
    #[serde(default)]
    pub coverage_lines_found: u64,
    #[serde(default)]
    pub coverage_lines_hit: u64,
    #[serde(default)]
    pub coverage_functions_found: u64,
    #[serde(default)]
    pub coverage_functions_hit: u64,
    #[serde(default)]
    pub coverage_branches_found: u64,
    #[serde(default)]
    pub coverage_branches_hit: u64,
    #[serde(default)]
    pub cyclomatic_complexity: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsloc: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRecord {
    pub path: String,
    pub relative_path: String,
    pub language: Option<Language>,
    pub size_bytes: u64,
    pub detected_encoding: Option<String>,
    pub raw_line_categories: RawLineCounts,
    pub effective_counts: EffectiveCounts,
    pub status: FileStatus,
    pub warnings: Vec<String>,
    pub generated: bool,
    pub minified: bool,
    pub vendor: bool,
    pub parse_mode: Option<ParseMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submodule: Option<String>,
    /// Line/function/branch coverage from an external LCOV file, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<FileCoverage>,
    /// Lexical style-guide adherence analysis; `None` for unsupported languages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_analysis: Option<StyleAnalysis>,
    /// Cyclomatic complexity approximation for this file (sum of branch decision keywords).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cyclomatic_complexity: Option<u32>,
    /// Logical SLOC estimate; `None` when the language does not support lexical LSLOC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsloc: Option<u32>,
    /// Git commit-count in the configured activity window that touched this file.
    /// `None` unless `analysis.activity_window_days` is set and the root is a git repo.
    /// Powers the hotspots view; distinct from the web layer's scan-to-scan churn rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_count: Option<u32>,
    /// ISO-8601 date of the most recent commit touching this file within the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit_date: Option<String>,
    /// Per-author line ownership for this file (blame-based), sorted by total lines owned
    /// descending. `None` unless `analysis.attribution` is enabled and the root is a git repo.
    /// `author_id` indexes into `AnalysisRun::authors`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ownership: Option<Vec<FileOwnership>>,
    /// Hash of raw file bytes — used for duplicate detection and scan-to-scan change detection.
    /// Persisted so a comparison loaded from two saved run JSONs can tell a genuine content change
    /// apart from an unchanged file even when the line counts are identical. `0` = not computed.
    #[serde(default)]
    pub content_hash: u64,
}

impl FileRecord {
    /// Heuristic: does this file hold unit tests? True when the lexical analyzer detected test
    /// symbols / assertions / suites, or the path follows a common test-file convention. Shared by
    /// the report and web layers so the classification stays identical across surfaces.
    pub fn is_test_file(&self) -> bool {
        let rc = &self.raw_line_categories;
        if rc.test_count > 0 || rc.test_assertion_count > 0 || rc.test_suite_count > 0 {
            return true;
        }
        let p = self.relative_path.to_ascii_lowercase().replace('\\', "/");
        p.contains("/tests/")
            || p.contains("/test/")
            || p.contains("/spec/")
            || p.contains("__tests__")
            || p.contains(".test.")
            || p.contains(".spec.")
            || p.contains("_test.")
            || p.contains("_spec.")
            || p.starts_with("test/")
            || p.starts_with("tests/")
    }
}

/// Per-language-family style aggregation within a `StyleSummary`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanguageStyleGroup {
    /// Display label, e.g. `"C / C++"`, `"Python"`, `"JavaScript"`.
    pub language_family: String,
    /// Number of files in this group.
    pub files_count: u32,
    /// Name of the guide with the highest average adherence.
    pub dominant_guide: String,
    /// Average adherence of the dominant guide (0-100).
    pub dominant_score_pct: u8,
    /// Most common indent style across the group.
    pub common_indent_style: String,
    /// Average guide adherence scores (guide name, 0-100) sorted descending.
    pub guide_avg_scores: Vec<(String, u8)>,
    /// Percentage of files (0-100) where ≤ 5 % of lines exceed the configured column threshold.
    pub line80_compliant_pct: u8,
    /// Same as `line80_compliant_pct` but named for the actual configured threshold.
    pub line_col_compliant_pct: u8,
}

/// Aggregate multi-language style-guide adherence across all analysed files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StyleSummary {
    /// Total files for which style data was produced.
    pub files_analyzed: u32,
    /// Most common indent style across *all* analysed files.
    pub common_indent_style: String,
    /// Percentage of all analysed files (0-100) with ≤ 5 % of lines over 80 chars (legacy, always 80).
    pub line80_compliant_pct: u8,
    /// Percentage of all analysed files (0-100) with ≤ 5 % of lines over `col_threshold` chars.
    pub line_col_compliant_pct: u8,
    /// Column-width threshold used for `line_col_compliant_pct` (from `analysis.style_col_threshold`).
    pub col_threshold: u16,
    /// Per-language-family breakdown, sorted by `files_count` descending.
    pub by_language: Vec<LanguageStyleGroup>,
}

/// Backward-compatible alias kept so that `sloc-report` and `sloc-web` can migrate
/// incrementally without a breaking change on the same release.
pub type CppStyleSummary = StyleSummary;

/// Per-submodule aggregated stats produced when `submodule_breakdown` is enabled.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmoduleSummary {
    pub name: String,
    pub relative_path: String,
    pub files_analyzed: u64,
    pub total_physical_lines: u64,
    pub code_lines: u64,
    pub comment_lines: u64,
    pub blank_lines: u64,
    pub language_summaries: Vec<LanguageSummary>,
    /// Short commit SHA (7 chars) of the submodule's own HEAD at scan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit_short: Option<String>,
    /// Full commit SHA of the submodule's own HEAD at scan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit_long: Option<String>,
    /// Branch name active in the submodule at scan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// Author of the submodule's most recent commit at scan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit_author: Option<String>,
    /// ISO 8601 author-date of the submodule's most recent commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit_date: Option<String>,
    /// URL of the submodule's `origin` remote as recorded in its `.git/config`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_remote_url: Option<String>,
}

/// A raw `(name, email)` pair exactly as recorded in git history (post-`.mailmap`). Multiple
/// raw identities can be folded into one [`Author`] when they share a normalized email.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct RawIdentity {
    pub name: String,
    pub email: String,
}

/// Line tallies bucketed the same three ways as [`LineCategory`]. `total_lines` is the sum of
/// the three category counts (i.e. physical lines owned).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthorLineCounts {
    pub code_lines: u64,
    pub comment_lines: u64,
    pub blank_lines: u64,
    pub total_lines: u64,
}

impl AuthorLineCounts {
    fn add_category(&mut self, cat: LineCategory) {
        match cat {
            LineCategory::Code => self.code_lines += 1,
            LineCategory::Comment => self.comment_lines += 1,
            LineCategory::Blank => self.blank_lines += 1,
        }
        self.total_lines += 1;
    }

    fn add(&mut self, other: &AuthorLineCounts) {
        self.code_lines += other.code_lines;
        self.comment_lines += other.comment_lines;
        self.blank_lines += other.blank_lines;
        self.total_lines += other.total_lines;
    }
}

/// One author's ownership of a single file. `author_id` indexes into [`AnalysisRun::authors`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileOwnership {
    pub author_id: u32,
    pub counts: AuthorLineCounts,
}

/// A resolved contributor: one human, possibly spanning several raw git identities that were
/// auto-merged because they share a normalized email. Cross-email merges (corporate login vs.
/// full name vs. last name) are a follow-up interactive step; Phase 1 only auto-merges the
/// high-confidence same-email case, which is always safe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Author {
    /// Stable index into [`AnalysisRun::authors`]; authors are ordered by code lines owned.
    pub id: u32,
    pub canonical_name: String,
    pub canonical_email: String,
    /// Every raw `(name, email)` pair folded into this author.
    pub aliases: Vec<RawIdentity>,
    /// Repo-wide roll-up across all files.
    pub counts: AuthorLineCounts,
    /// Number of commits authored by this contributor across the whole repository history (all
    /// identities folded into this author). Counted by a single metadata-only `git log` pass, so
    /// it reflects authored commits independent of how many lines currently survive. `0` when
    /// attribution did not run, the path is not a git repo, or the history read failed.
    #[serde(default)]
    pub commit_count: u64,
}

/// High-level outcome of a coverage-file ingestion attempt. Lets CI adopters distinguish an
/// oxide-sloc ingestion problem (bad path / unparseable file / path-mismatch) from a build-or-test
/// configuration problem (no coverage ever produced).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CoverageOutcome {
    /// A coverage file was resolved but could not be read from disk.
    ReadError,
    /// The file was read but the parser produced zero coverage entries (wrong/empty format).
    ParsedNoEntries,
    /// Entries parsed, but none matched any scanned source path (path-prefix mismatch).
    NoMatch,
    /// At least one scanned file was matched to a coverage entry.
    Matched,
}

/// Diagnostics describing how a supplied coverage file was ingested. Attached to [`AnalysisRun`]
/// only when a coverage file was actually resolved (so `None` == "no coverage file was supplied").
/// Surfaced in HTML/PDF report metadata so adopters can tell why no coverage is displayed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoverageDiagnostics {
    /// The resolved coverage-file path that was attempted (as given / env-resolved).
    pub resolved_path: String,
    /// High-level ingestion outcome.
    pub outcome: CoverageOutcome,
    /// Number of coverage entries parsed from the file.
    #[serde(default)]
    pub entries_parsed: usize,
    /// Number of scanned source files matched to a coverage entry.
    #[serde(default)]
    pub files_matched: u32,
    /// Number of scanned source files with no matching coverage entry.
    #[serde(default)]
    pub files_unmatched: u32,
    /// Human-readable detail (parser error text, or a hint). Empty when not applicable.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisRun {
    pub tool: ToolMetadata,
    pub environment: EnvironmentMetadata,
    pub effective_configuration: AppConfig,
    pub input_roots: Vec<String>,
    pub summary_totals: SummaryTotals,
    pub totals_by_language: Vec<LanguageSummary>,
    pub per_file_records: Vec<FileRecord>,
    pub skipped_file_records: Vec<FileRecord>,
    pub warnings: Vec<String>,
    /// Non-empty only when `discovery.submodule_breakdown` is enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submodule_summaries: Vec<SubmoduleSummary>,
    /// Short git commit SHA (7 chars) at scan time, if the project is a git repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit_short: Option<String>,
    /// Full git commit SHA at scan time, if the project is a git repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit_long: Option<String>,
    /// Git branch active at scan time, if the project is a git repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// Author of the last git commit at scan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit_author: Option<String>,
    /// Comma-separated git tags pointing at HEAD at scan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_tags: Option<String>,
    /// Nearest ancestor release tag (output of `git describe --tags --abbrev=0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_nearest_tag: Option<String>,
    /// ISO 8601 author-date of the last git commit at scan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit_date: Option<String>,
    /// URL of the `origin` remote as recorded in `.git/config` at scan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_remote_url: Option<String>,
    /// Multi-language style-guide adherence; `None` when no supported files were analysed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_summary: Option<StyleSummary>,
    /// COCOMO I (Basic) effort/schedule estimate derived from total code SLOC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cocomo: Option<CocomoEstimate>,
    /// Unique Lines of Code: count of distinct non-blank code lines across all analyzed files.
    #[serde(default)]
    pub uloc: u64,
    /// `DRYness` percentage: `uloc / total_code_lines × 100`. `None` when code lines = 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dryness_pct: Option<f32>,
    /// Groups of files with identical content (relative paths). Only non-singleton groups included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duplicate_groups: Vec<Vec<String>>,
    /// Number of duplicate files excluded from SLOC totals (when `exclude_duplicates` is set).
    #[serde(default)]
    pub duplicates_excluded: usize,
    /// Per-author code-ownership roll-up, ordered by code lines owned (descending). Non-empty
    /// only when `analysis.attribution` is enabled and the scan root is a git repo. Author
    /// indices are referenced by `FileRecord::ownership`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<Author>,
    /// Diagnostics for a supplied coverage file. `None` when no coverage file was supplied; `Some`
    /// records the resolved path and ingestion outcome (read error / no entries / no match / match)
    /// so CI adopters can distinguish an ingestion problem from a missing-coverage build config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_diagnostics: Option<CoverageDiagnostics>,
    /// Classification of the *kind* of work merged into the repo over the git-activity window,
    /// derived from the branch-name prefixes recovered from merge commits (`feature/`, `fix/`,
    /// `hotfix/`, …). `None` on a non-git path, when the window is disabled, or when no merge
    /// commits were found. See [`BranchActivity`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_activity: Option<BranchActivity>,
}

/// Branch-prefix "work category" summary for a scan. Populated from merge commits within the
/// git-activity window (`analysis.activity_window_days`): each merge commit's subject preserves
/// the merged branch name even after the branch is deleted, so this survives
/// `delete_branch_on_merge` workflows where a live `git branch` listing would miss them.
///
/// Squash-merge workflows collapse a branch to a single non-merge commit with no branch name in
/// the subject; those merges are not recoverable and are not represented here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchActivity {
    /// History window (days) that was scanned for merge commits.
    pub window_days: u32,
    /// Per-category tally over the whole window, ordered by count descending. Categories are the
    /// normalized buckets from [`classify_branch_prefix`] (`feature`, `fix`, `hotfix`, `release`,
    /// `chore`, `docs`, `refactor`, `other`).
    pub categories: Vec<BranchCategoryCount>,
    /// Individual merged-branch records within the window, so a scan-to-scan comparison can
    /// re-tally only the merges newer than the baseline without any further git access.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merges: Vec<MergedBranch>,
}

/// Count of merged branches that fell into one normalized work category.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchCategoryCount {
    pub category: String,
    pub count: u32,
}

/// One branch recovered from a merge commit within the activity window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergedBranch {
    /// Short commit SHA of the merge commit.
    pub commit: String,
    /// ISO 8601 author-date of the merge commit, used to filter "since last scan". `None` if the
    /// date could not be parsed from the log line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Raw branch name extracted from the merge subject, e.g. `feature/login`.
    pub branch: String,
    /// Normalized work category (see [`classify_branch_prefix`]).
    pub category: String,
}

impl AnalysisRun {
    /// Dominant work category recorded in this run's branch activity (highest-count non-`other`,
    /// falling back to `other`), suitable for a compact history badge. `None` when the run
    /// captured no branch activity.
    #[must_use]
    pub fn dominant_branch_category(&self) -> Option<String> {
        self.branch_activity
            .as_ref()
            .and_then(|a| dominant_branch_category(&a.categories))
    }
}

#[derive(Default)]
struct GitInfo {
    commit_short: Option<String>,
    commit_long: Option<String>,
    branch: Option<String>,
    author: Option<String>,
    tags: Option<String>,
    nearest_tag: Option<String>,
    commit_date: Option<String>,
    remote_url: Option<String>,
}

/// Return `true` if `dir` is itself the top level of a git repository — i.e. it
/// contains a `.git` directory, or a `.git` *file* (worktree/submodule pointer)
/// that resolves to a real gitdir. Tests `dir` only; does not walk up.
fn is_git_root(dir: &Path) -> bool {
    let candidate = dir.join(".git");
    if candidate.is_dir() {
        return true;
    }
    candidate.is_file() && resolve_git_file_pointer(&candidate, dir).is_some()
}

/// Locate the `.git` directory by walking up from `start`.
/// Handles plain repos, worktrees (`.git` is a file with `gitdir:` pointer), and
/// submodules. Returns `None` if no git repo is found.
fn find_git_dir(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let candidate = dir.join(".git");
        if candidate.is_dir() {
            return Some(candidate);
        }
        if candidate.is_file()
            && let Some(resolved) = resolve_git_file_pointer(&candidate, dir)
        {
            return Some(resolved);
        }
        current = dir.parent();
    }
    None
}

/// Resolve a `.git` *file* (worktree/submodule pointer) to the absolute path it
/// points to. Returns `None` if the file is unreadable or lacks a `gitdir:` line,
/// or if the resolved path is not an existing directory.
fn resolve_git_file_pointer(file: &Path, base_dir: &Path) -> Option<PathBuf> {
    let content = fs::read_to_string(file).ok()?;
    let ptr = content.trim().strip_prefix("gitdir: ")?;
    // Normalise forward-slash paths to the OS separator so that Path operations
    // (join, exists, canonicalize) work correctly on Windows.
    let ptr_native = ptr.replace('/', std::path::MAIN_SEPARATOR_STR);
    let resolved = if Path::new(&ptr_native).is_absolute() {
        PathBuf::from(&ptr_native)
    } else {
        base_dir.join(&ptr_native)
    };
    // canonicalize resolves ".." components and symlinks; fall back to the
    // un-canonicalized path if it fails (e.g. some Windows configurations
    // return a UNC "\\?\" prefix that confuses later path operations).
    let final_path = match resolved.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            // When the path can't be canonicalized we cannot normalize `..`
            // components, so refuse any pointer that contains them — an
            // untrusted `.git` file (e.g. delivered inside an uploaded tarball)
            // must not redirect metadata reads out of the tree via traversal.
            if resolved
                .components()
                .any(|c| c == std::path::Component::ParentDir)
            {
                return None;
            }
            resolved
        }
    };
    // Only follow a pointer that lands on a real git directory (one carrying a
    // `HEAD`). This stops a crafted pointer from aiming metadata reads at an
    // arbitrary host directory while still resolving genuine worktrees and
    // submodule gitdirs.
    if final_path.is_dir() && final_path.join("HEAD").is_file() {
        Some(final_path)
    } else {
        None
    }
}

/// Resolve a git ref name (e.g. `refs/heads/main`) to a full 40-char commit SHA.
/// Checks loose ref files first, then `packed-refs`.
fn resolve_ref(git_dir: &Path, refname: &str) -> Option<String> {
    // The refname comes from an untrusted `HEAD`/`packed-refs` file in the
    // scanned tree. Reject any value that could escape `git_dir` when joined
    // component-wise (`..`, absolute, or backslash-bearing), so a crafted HEAD
    // cannot make us read arbitrary hex-shaped files from the host.
    if refname.is_empty()
        || refname.starts_with('/')
        || refname.contains('\\')
        || refname.split('/').any(|c| c == ".." || c == ".")
    {
        return None;
    }
    // Build the OS-native path to the loose ref file by joining each
    // forward-slash component individually.  This produces the correct
    // separator on every platform without any manual replacement.
    let ref_path = refname
        .split('/')
        .fold(git_dir.to_path_buf(), |p, c| p.join(c));
    if ref_path.exists() {
        let sha = fs::read_to_string(&ref_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| s.len() >= 40 && s.chars().all(|c| c.is_ascii_hexdigit()));
        if sha.is_some() {
            return sha;
        }
    }
    // Packed refs: each line is "<sha> <refname>" (lines starting with '#' are
    // comments; lines starting with '^' are peeled tag objects to skip).
    // str::lines() handles both \n and \r\n, so Windows line endings are fine.
    let packed = fs::read_to_string(git_dir.join("packed-refs")).ok()?;
    for line in packed.lines() {
        if line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        let mut cols = line.splitn(2, ' ');
        let sha = cols.next()?;
        let name = cols.next()?.trim();
        if name == refname {
            return Some(sha.to_string());
        }
    }
    None
}

/// Extract the URL value from a `url = <value>` git-config line, returning `None` if absent or empty.
fn parse_url_line(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("url")?;
    let rest = rest.trim_start_matches([' ', '\t']);
    let url = rest.strip_prefix('=')?.trim();
    if url.is_empty() { None } else { Some(url) }
}

/// Remove any `userinfo` component (`user:pass@`) from a remote URL so embedded
/// credentials are never published into a report. The host and path are kept.
fn redact_url_credentials(url: &str) -> String {
    // Only the authority (between `://` and the first `/`) can carry userinfo.
    let Some(scheme_end) = url.find("://") else {
        // scp-like syntax `user@host:path` — strip a leading `user@`.
        return match url.split_once('@') {
            Some((_, rest)) if !rest.is_empty() => rest.to_owned(),
            _ => url.to_owned(),
        };
    };
    let (scheme, rest) = url.split_at(scheme_end + 3);
    let (authority, tail) = rest.split_once('/').map_or((rest, ""), |(a, t)| (a, t));
    let sep = if tail.is_empty() { "" } else { "/" };
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}{host}{sep}{tail}"),
        None => url.to_owned(),
    }
}

/// Parse `.git/config` and return the URL of the `origin` remote, if present.
/// Embedded credentials are redacted so they cannot leak into a report.
fn read_git_remote_url(git_dir: &Path) -> Option<String> {
    let config = fs::read_to_string(git_dir.join("config")).ok()?;
    let mut in_origin = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_origin = trimmed == r#"[remote "origin"]"#;
        } else if in_origin && let Some(url) = parse_url_line(trimmed) {
            return Some(redact_url_credentials(url));
        }
    }
    None
}

/// Detect git metadata by reading `.git/` files directly — no `git` executable
/// needed. Falls back gracefully for detached HEADs, shallow clones, and missing
/// reflogs.
fn detect_git_for_run(project_path: &Path) -> GitInfo {
    // Resolve the CI branch early so it can fill in any gap in git metadata.
    let ci_branch = ci_branch_from_env();

    let Some(git_dir) = find_git_dir(project_path) else {
        // No .git directory (e.g. scanning a non-repo path in CI). Use whatever
        // the CI system tells us about the branch.
        return GitInfo {
            branch: ci_branch,
            ..GitInfo::default()
        };
    };

    let head_raw = match fs::read_to_string(git_dir.join("HEAD")) {
        Ok(s) => s.trim().to_string(),
        Err(_) => {
            return GitInfo {
                branch: ci_branch,
                ..GitInfo::default()
            };
        }
    };

    let (branch_from_head, commit_long) = head_raw.strip_prefix("ref: ").map_or_else(
        || {
            if head_raw.len() >= 40 && head_raw.chars().all(|c| c.is_ascii_hexdigit()) {
                // Detached HEAD — HEAD file is the commit SHA (common in CI checkouts).
                (None, Some(head_raw[..40].to_string()))
            } else {
                (None, None)
            }
        },
        |refname| {
            let branch = refname
                .strip_prefix("refs/heads/")
                .map(|b| b.trim().to_string());
            let sha = resolve_ref(&git_dir, refname.trim());
            (branch, sha)
        },
    );
    // Prefer the branch name derived from the HEAD ref; fall back to the CI
    // env var (covers detached-HEAD checkouts done by Jenkins, GitHub Actions, etc.).
    let branch = branch_from_head.or(ci_branch);

    let commit_short = commit_long
        .as_deref()
        .map(|s| s.chars().take(7).collect::<String>());

    let author = run_git_cmd(project_path, &["log", "-1", "--format=%an", "HEAD"]);
    let commit_date = run_git_cmd(project_path, &["log", "-1", "--format=%aI", "HEAD"]);
    let remote_url = read_git_remote_url(&git_dir);

    // Tags and nearest-tag still require git CLI — try it as a best-effort bonus
    // but don't block on it. If git isn't available these will simply be None.
    let tags = run_git_cmd(project_path, &["tag", "--points-at", "HEAD"]).map(|t| {
        t.lines()
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    });
    let nearest_tag = run_git_cmd(project_path, &["describe", "--tags", "--abbrev=0", "HEAD"]);

    GitInfo {
        commit_short,
        commit_long,
        branch,
        author,
        tags,
        nearest_tag,
        commit_date,
        remote_url,
    }
}

/// Run a git command as a best-effort supplemental source.
fn run_git_cmd(dir: &Path, args: &[&str]) -> Option<String> {
    // Try the bare name first (works when git is on PATH), then fall back to
    // absolute paths for service accounts that run with a stripped PATH.
    // Unix paths silently fail on Windows and vice-versa.
    let candidates: &[&str] = &[
        // Works on all platforms when git is on PATH
        "git",
        // Common Linux / macOS install locations
        "/usr/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
        // Git for Windows default installation paths
        r"C:\Program Files\Git\cmd\git.exe",
        r"C:\Program Files\Git\bin\git.exe",
        r"C:\Program Files (x86)\Git\cmd\git.exe",
    ];
    for &exe in candidates {
        let result = std::process::Command::new(exe)
            // `safe.directory=*` is retained deliberately: scanning trees owned
            // by another user is a core feature. But the scanned tree is
            // untrusted, and git honors repo-local `.git/config`, so a planted
            // config could name a program git executes (code execution as the
            // scanning user). Command-line `-c` has the highest config
            // precedence (beating repo config and `include.path`), so we pin
            // every key that can spawn a helper to an inert value. These cover
            // the log/tag/describe metadata reads this module performs.
            .args(["-c", "safe.directory=*"])
            .args(["-c", "core.fsmonitor=false"])
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(["-c", "log.showSignature=false"])
            .args(["-c", "gpg.program=false"])
            .args(["-c", "gpg.ssh.program=false"])
            .args(["-c", "diff.external=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if result.is_some() {
            return result;
        }
    }
    None
}

/// Per-file git activity (commit-count + last-change date) over `window_days`, computed
/// with a single `git log --name-status` pass. Keys are paths relative to `project_path`
/// (via `--relative`), matching `FileRecord::relative_path`. Best-effort: returns an empty
/// map when git is unavailable or the path is not a repository — a scan never fails on this.
fn detect_file_activity(
    project_path: &Path,
    window_days: u32,
) -> HashMap<String, (u32, Option<String>)> {
    let since = format!("--since={window_days} days ago");
    // `--relative` limits output to (and reports paths relative to) the scan directory, so
    // the keys line up with FileRecord::relative_path even when scanning a repo subdirectory.
    // %x00 prefixes each commit header with a NUL, distinguishing it from name-status lines.
    let out = run_git_cmd(
        project_path,
        &[
            "-c",
            "core.quotepath=false",
            "log",
            since.as_str(),
            "--no-merges",
            "--name-status",
            "--relative",
            "--pretty=format:%x00%aI",
        ],
    );
    out.map(|s| parse_activity_log(&s)).unwrap_or_default()
}

/// Parse `git log --name-status` output (NUL-prefixed commit headers) into a
/// path → (`commit_count`, `last_commit_date`) map. `git log` emits newest-first, so the
/// first time a path appears is its most recent change. Renames are attributed to the new path.
fn parse_activity_log(out: &str) -> HashMap<String, (u32, Option<String>)> {
    let mut map: HashMap<String, (u32, Option<String>)> = HashMap::new();
    let mut current_date: Option<String> = None;
    for line in out.lines() {
        if let Some(date) = line.strip_prefix('\u{0}') {
            let d = date.trim();
            current_date = (!d.is_empty()).then(|| d.to_owned());
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        // name-status line: "STATUS\tpath" or "Rxxx\told\tnew" / "Cxxx\told\tnew".
        let mut fields = line.split('\t');
        let status = fields.next().unwrap_or("");
        let path = if status.starts_with('R') || status.starts_with('C') {
            fields.next_back()
        } else {
            fields.next()
        };
        let Some(path) = path.map(str::trim).filter(|p| !p.is_empty()) else {
            continue;
        };
        let entry = map.entry(path.to_owned()).or_insert((0, None));
        entry.0 += 1;
        if entry.1.is_none() {
            entry.1.clone_from(&current_date);
        }
    }
    map
}

/// Normalize a branch name to a work category by its prefix. Synonyms collapse to one canonical
/// bucket; anything without a recognized prefix is `"other"`. Case-insensitive on the prefix.
///
/// `feature`←`feature/`|`feat/`; `fix`←`fix/`|`bugfix/`; `hotfix`←`hotfix/`; `release`←`release/`;
/// `chore`←`chore/`|`build/`; `docs`←`docs/`; `refactor`←`refactor/`; else `other`.
#[must_use]
pub fn classify_branch_prefix(name: &str) -> &'static str {
    let lower = name.trim().to_ascii_lowercase();
    // Longest/most-specific synonyms first so e.g. `feature/` is not shadowed by a shorter match.
    const RULES: &[(&str, &str)] = &[
        ("feature/", "feature"),
        ("feat/", "feature"),
        ("bugfix/", "fix"),
        ("fix/", "fix"),
        ("hotfix/", "hotfix"),
        ("release/", "release"),
        ("chore/", "chore"),
        ("build/", "chore"),
        ("docs/", "docs"),
        ("refactor/", "refactor"),
    ];
    for (prefix, category) in RULES {
        if lower.starts_with(prefix) {
            return category;
        }
    }
    "other"
}

/// Human-readable label and canonical data-palette colour (hex) for a normalized work category.
/// Colours mirror the app-standard chart palette so every surface renders a category the same way.
/// Unknown categories fall back to the `other` label and a neutral tone.
#[must_use]
pub fn branch_category_display(category: &str) -> (&'static str, &'static str) {
    match category {
        "feature" => ("Feature", "#C45C10"),
        "fix" => ("Fix", "#2A6846"),
        "hotfix" => ("Hotfix", "#B23030"),
        "release" => ("Release", "#4472C4"),
        "chore" => ("Chore", "#D4A017"),
        "docs" => ("Docs", "#805099"),
        "refactor" => ("Refactor", "#2E75B6"),
        _ => ("Other", "#7b675b"),
    }
}

/// Branch-prefix "work category" summary over `window_days`, computed with a single
/// `git log --merges` pass. Each merge commit's subject preserves the merged branch name even
/// after the branch is deleted. Best-effort: returns `None` when git is unavailable, the path is
/// not a repository, or no merge commits fall within the window — a scan never fails on this.
fn detect_branch_activity(project_path: &Path, window_days: u32) -> Option<BranchActivity> {
    let since = format!("--since={window_days} days ago");
    // %x1f (unit separator) delimits short-sha / author-date / subject on one line per merge.
    let out = run_git_cmd(
        project_path,
        &[
            "log",
            "--merges",
            since.as_str(),
            "--pretty=format:%h%x1f%aI%x1f%s",
        ],
    )?;
    let merges = parse_merge_log(&out);
    if merges.is_empty() {
        return None;
    }
    Some(BranchActivity {
        window_days,
        categories: tally_branch_categories(&merges),
        merges,
    })
}

/// Parse `git log --merges --pretty=format:%h%x1f%aI%x1f%s` output into merged-branch records,
/// skipping merge commits whose subject carries no recoverable branch name.
fn parse_merge_log(out: &str) -> Vec<MergedBranch> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\u{1f}');
            let commit = fields.next()?.trim();
            let date = fields.next().map(str::trim).filter(|d| !d.is_empty());
            let subject = fields.next().unwrap_or("");
            let branch = extract_merge_branch(subject)?;
            (!commit.is_empty()).then(|| MergedBranch {
                commit: commit.to_owned(),
                date: date.map(str::to_owned),
                category: classify_branch_prefix(&branch).to_owned(),
                branch,
            })
        })
        .collect()
}

/// Recover the merged branch name from a merge-commit subject. Handles the default messages of
/// `git merge` and the GitHub/GitLab/Bitbucket merge-commit strategy:
/// - `Merge branch 'X'` / `Merge branch 'X' into Y` → `X`
/// - `Merge remote-tracking branch 'origin/X'` → `X`
/// - `Merge pull request #N from owner/X` → `X`
///
/// Returns `None` when no branch token can be isolated (e.g. a squash or an octopus/ff subject).
fn extract_merge_branch(subject: &str) -> Option<String> {
    let s = subject.trim();
    // `Merge pull request #42 from owner/feature/login`
    if let Some(rest) = s.strip_prefix("Merge pull request") {
        let after_from = rest.split_once(" from ")?.1.trim();
        let token = after_from.split_whitespace().next()?;
        // Strip the leading `owner/` (fork/namespace) to leave the branch path.
        let branch = token.split_once('/').map_or(token, |(_, b)| b);
        return (!branch.is_empty()).then(|| branch.to_owned());
    }
    // `Merge branch 'X'` / `Merge remote-tracking branch 'origin/X'` (quoted branch token).
    if s.starts_with("Merge ") && s.contains('\'') {
        let inside = s.split('\'').nth(1)?.trim();
        // Drop a leading remote segment like `origin/`.
        let branch = inside.strip_prefix("origin/").unwrap_or(inside);
        return (!branch.is_empty()).then(|| branch.to_owned());
    }
    None
}

/// Tally merged-branch records per normalized category, ordered by count descending (then category
/// name for stable output).
#[must_use]
pub fn tally_branch_categories(merges: &[MergedBranch]) -> Vec<BranchCategoryCount> {
    let mut counts: HashMap<&str, u32> = HashMap::new();
    for m in merges {
        *counts.entry(m.category.as_str()).or_insert(0) += 1;
    }
    let mut out: Vec<BranchCategoryCount> = counts
        .into_iter()
        .map(|(category, count)| BranchCategoryCount {
            category: category.to_owned(),
            count,
        })
        .collect();
    out.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.category.cmp(&b.category))
    });
    out
}

/// The dominant work category for a set of per-category counts: the highest-count category that
/// isn't `other`, falling back to `other` only when nothing else is present.
#[must_use]
pub fn dominant_branch_category(categories: &[BranchCategoryCount]) -> Option<String> {
    categories
        .iter()
        .filter(|c| c.category != "other")
        .max_by(|a, b| {
            a.count
                .cmp(&b.count)
                .then_with(|| b.category.cmp(&a.category))
        })
        .or_else(|| categories.iter().find(|c| c.category == "other"))
        .map(|c| c.category.clone())
}

/// Update the shared phase label (if the caller supplied one) so a polling UI can show which
/// stage the scan is in. No-op when `progress` or its phase handle is absent.
fn set_progress_phase(progress: Option<&ProgressCounters>, label: &str) {
    if let Some(phase) = progress.and_then(|p| p.phase.as_ref())
        && let Ok(mut current) = phase.lock()
    {
        *current = label.to_string();
    }
}

/// One physical line's classification paired with the git identity that last touched it.
type BlamePairs = Vec<(LineCategory, RawIdentity)>;

/// Blame every analyzed file under `root`, attribute each physical line to its last author,
/// bucket it as code / comment / blank, and roll the tallies up per resolved contributor.
///
/// Mutates each `FileRecord` in place (populating `ownership`) and returns the repo-wide author
/// list ordered by code lines owned (descending). Best-effort: files that fail to blame or read
/// are silently skipped, so a partial result is always safe.
///
/// The `git blame` subprocess per file dominates the whole scan on large repositories, so the
/// blame calls are fanned out across the analysis thread pool. Only the folding into the shared
/// `AuthorResolver` runs sequentially (in stable index order) to keep author ids deterministic.
/// Progress is reported via `progress.attrib_done`/`attrib_total`, and `cancel` is honoured
/// between files so an aborted scan stops promptly. The whole pass is opt-in behind
/// `analysis.attribution`.
fn attribute_ownership(
    root: &Path,
    records: &mut [FileRecord],
    progress: Option<&ProgressCounters>,
    cancel: Option<&AtomicBool>,
) -> Vec<Author> {
    // Surface the phase to any polling UI: after file counting ends the blame pass is by far the
    // longest stage, and without this the scan looks finished-but-stalled with no updates.
    set_progress_phase(progress, "Attributing authorship");

    // Only files with a detected language are blameable. Collect their indices up front so the
    // attribution total is exact and the parallel pass has a stable work-list.
    let indices: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, rec)| rec.language.is_some())
        .map(|(i, _)| i)
        .collect();
    if let Some(p) = progress {
        p.attrib_total.store(indices.len(), Ordering::Relaxed);
        p.attrib_done.store(0, Ordering::Relaxed);
    }

    let attrib_done = progress.map(|p| p.attrib_done.as_ref());
    let blamed = parallel_blame(root, records, &indices, cancel, attrib_done);

    // Fold per-file results into the resolver sequentially, in index order, so author ids stay
    // deterministic regardless of which thread finished which file first.
    let mut resolver = AuthorResolver::default();
    for (pos, &idx) in indices.iter().enumerate() {
        let Some(pairs) = blamed.get(pos).and_then(Option::as_ref) else {
            continue;
        };
        let mut per_file: HashMap<u32, AuthorLineCounts> = HashMap::new();
        for (category, ident) in pairs {
            let id = resolver.resolve(ident);
            per_file.entry(id).or_default().add_category(*category);
        }

        let mut ownership: Vec<FileOwnership> = per_file
            .into_iter()
            .map(|(author_id, counts)| {
                resolver.authors[author_id as usize].counts.add(&counts);
                FileOwnership { author_id, counts }
            })
            .collect();
        ownership.sort_by_key(|entry| std::cmp::Reverse(entry.counts.total_lines));
        records[idx].ownership = Some(ownership);
    }

    resolver.finish(records)
}

/// Attach each resolved author's total commit count from one metadata-only `git log` walk (author
/// name + email per commit, no diffs). Commits are bucketed by the *same* normalized-email key the
/// blame attribution uses, then summed over each author's folded aliases, so the counts line up
/// exactly with the merged contributors already shown. Best-effort: a non-git path or any git
/// failure leaves every `commit_count` at its `0` default. Cheap relative to the per-file blame
/// pass that already ran — a single subprocess whose cost scales with commit count, not tree size.
fn attach_commit_counts(root: &Path, authors: &mut [Author]) {
    if authors.is_empty() {
        return;
    }
    // `%an`/`%ae` are the raw (non-mailmap) author name/email — matching the raw identities blame
    // produced — separated by a unit-separator byte that cannot appear in either field.
    let Some(out) = run_git_cmd(root, &["log", "--pretty=format:%an%x1f%ae"]) else {
        return;
    };
    let mut by_key: HashMap<String, u64> = HashMap::new();
    for line in out.lines() {
        let mut parts = line.splitn(2, '\u{1f}');
        let name = parts.next().unwrap_or("").to_owned();
        let email = parts.next().unwrap_or("").to_owned();
        let key = normalize_email_key(&RawIdentity { name, email });
        *by_key.entry(key).or_default() += 1;
    }
    for author in authors.iter_mut() {
        // Sum the distinct keys of this author's aliases so two spellings that collapsed into one
        // author contribute once each, never double-counting a shared key.
        let keys: HashSet<String> = author.aliases.iter().map(normalize_email_key).collect();
        author.commit_count = keys.iter().filter_map(|k| by_key.get(k)).sum();
    }
}

/// Rebuild a scoped author roll-up from the per-file `ownership` already present on `records`,
/// remapping each [`FileOwnership::author_id`] to a compact, local index.
///
/// Used when a sub-report (e.g. one git submodule) is split out of a parent run: the child keeps
/// only a subset of the parent's `per_file_records`, whose `ownership` entries still index into the
/// parent's [`AnalysisRun::authors`]. This recomputes each author's `counts` from just those files,
/// drops authors who own nothing in the subset, orders them by code lines owned (descending), and
/// rewrites the records' `author_id`s in place so they resolve against the returned list. Returns an
/// empty vec when attribution never ran (no ownership on any record).
#[must_use]
pub fn scope_authors_to_records(
    parent_authors: &[Author],
    records: &mut [FileRecord],
) -> Vec<Author> {
    // Sum each referenced parent author's line counts across just the scoped records.
    let acc = accumulate_scoped_author_counts(records);
    if acc.is_empty() {
        return Vec::new();
    }

    // Order authors by code lines owned (descending), tie-broken by parent id for stability.
    let mut parent_ids: Vec<u32> = acc.keys().copied().collect();
    parent_ids.sort_by(|&a, &b| acc[&b].code_lines.cmp(&acc[&a].code_lines).then(a.cmp(&b)));

    let mut remap: HashMap<u32, u32> = HashMap::new();
    let mut scoped: Vec<Author> = Vec::with_capacity(parent_ids.len());
    for (new_id, parent_id) in parent_ids.iter().enumerate() {
        let new_id = new_id as u32;
        remap.insert(*parent_id, new_id);
        let counts = acc[parent_id];
        // The parent list should always contain the referenced id; fall back defensively.
        match parent_authors.get(*parent_id as usize) {
            Some(pa) => scoped.push(Author {
                id: new_id,
                canonical_name: pa.canonical_name.clone(),
                canonical_email: pa.canonical_email.clone(),
                aliases: pa.aliases.clone(),
                counts,
                // Repo-wide authored-commit total (not re-scoped to this subset — best effort).
                commit_count: pa.commit_count,
            }),
            None => scoped.push(Author {
                id: new_id,
                canonical_name: "Unknown".to_string(),
                canonical_email: String::new(),
                aliases: Vec::new(),
                counts,
                commit_count: 0,
            }),
        }
    }

    // Rewrite each record's ownership author_ids to the new compact indices.
    rewrite_ownership_author_ids(records, &remap);

    scoped
}

/// Sum each referenced parent author's line counts across just the scoped `records`, keyed by the
/// parent author id. Extracted from [`scope_authors_to_records`] to keep its complexity in check.
fn accumulate_scoped_author_counts(records: &[FileRecord]) -> HashMap<u32, AuthorLineCounts> {
    let mut acc: HashMap<u32, AuthorLineCounts> = HashMap::new();
    for rec in records {
        let Some(ownership) = rec.ownership.as_ref() else {
            continue;
        };
        for fo in ownership {
            acc.entry(fo.author_id).or_default().add(&fo.counts);
        }
    }
    acc
}

/// Rewrite each record's ownership `author_id`s through `remap` (parent id → compact scoped id),
/// in place. Ids absent from `remap` are left unchanged. Companion to [`scope_authors_to_records`].
fn rewrite_ownership_author_ids(records: &mut [FileRecord], remap: &HashMap<u32, u32>) {
    for rec in records.iter_mut() {
        let Some(ownership) = rec.ownership.as_mut() else {
            continue;
        };
        for fo in ownership.iter_mut() {
            if let Some(&new_id) = remap.get(&fo.author_id) {
                fo.author_id = new_id;
            }
        }
    }
}

/// Blame a single record: read the working-tree bytes, classify each physical line, and pair it
/// with the git identity that last touched it. `None` when the file has no language, can't be
/// read, or `git blame` produced nothing (non-git path, shallow clone). The category/identity
/// lists are zipped by the shorter of the two — trailing-newline / CRLF quirks can differ by one.
fn blame_one(root: &Path, rec: &FileRecord) -> Option<BlamePairs> {
    let language = rec.language?;
    let bytes = std::fs::read(&rec.path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let categories = classify_physical_lines(language, &text);
    let blame = blame_line_identities(root, &rec.relative_path);
    if blame.is_empty() {
        return None;
    }
    Some(categories.into_iter().zip(blame).collect())
}

/// Run `blame_one` over `indices` (into `records`) across a work-stealing thread pool, returning
/// results index-aligned with `indices`. Each worker atomically claims the next file, so a slow
/// blame on one huge file never stalls the others. `attrib_done` is bumped per file for live
/// progress; `cancel` is polled between files so an aborted scan stops without finishing the pool.
fn parallel_blame(
    root: &Path,
    records: &[FileRecord],
    indices: &[usize],
    cancel: Option<&AtomicBool>,
    attrib_done: Option<&AtomicUsize>,
) -> Vec<Option<BlamePairs>> {
    let n = indices.len();
    if n == 0 {
        return Vec::new();
    }
    let thread_count = std::thread::available_parallelism().map_or(DEFAULT_ANALYSIS_THREADS, |t| {
        t.get().min(MAX_ANALYSIS_THREADS)
    });
    let next_index = AtomicUsize::new(0);

    let chunks: Vec<Vec<(usize, Option<BlamePairs>)>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(thread_count);
        for _ in 0..thread_count {
            handles.push(
                s.spawn(|| blame_worker(root, records, indices, &next_index, cancel, attrib_done)),
            );
        }
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });

    let mut out: Vec<Option<BlamePairs>> = (0..n).map(|_| None).collect();
    for chunk in chunks {
        for (pos, payload) in chunk {
            out[pos] = payload;
        }
    }
    out
}

/// One work-stealing worker for [`parallel_blame`]: claim file positions from `next_index` until
/// exhausted or cancelled, blaming each and recording `(pos, result)` pairs. Bumps `attrib_done`
/// per file for live progress. Extracted so the spawn closure stays shallow and low-complexity.
fn blame_worker(
    root: &Path,
    records: &[FileRecord],
    indices: &[usize],
    next_index: &AtomicUsize,
    cancel: Option<&AtomicBool>,
    attrib_done: Option<&AtomicUsize>,
) -> Vec<(usize, Option<BlamePairs>)> {
    let n = indices.len();
    let mut local: Vec<(usize, Option<BlamePairs>)> = Vec::new();
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let pos = next_index.fetch_add(1, Ordering::Relaxed);
        if pos >= n {
            break;
        }
        let payload = blame_one(root, &records[indices[pos]]);
        if let Some(done) = attrib_done {
            done.fetch_add(1, Ordering::Relaxed);
        }
        local.push((pos, payload));
    }
    local
}

/// How costly the per-author attribution (git blame) pass is expected to be for a repository,
/// used to warn the user and to auto-default attribution off on pathologically large trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionSeverity {
    /// Small repo — attribution finishes in seconds. Recommended on.
    Light,
    /// Mid-size repo — attribution adds up to a couple of minutes. On, but flagged.
    Moderate,
    /// Very large repo (e.g. a monorepo with many submodules) — attribution can take many
    /// minutes. Recommended off by default; the user can still opt in.
    Heavy,
}

/// A cheap up-front estimate of the attribution (git blame) cost for a repository, computed from
/// git metadata alone (no filesystem walk, no file reads) so it can run while the user is still
/// configuring the scan. [`Self::blameable_files`] counts tracked files — including submodule
/// working trees via `--recurse-submodules` — whose name maps to a supported language, which is
/// exactly the set the blame pass would process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttributionEstimate {
    /// Whether the path is a git repository at all (attribution is a no-op otherwise).
    pub is_git: bool,
    /// Number of tracked, language-detected files that would be blamed (submodules included).
    pub blameable_files: u64,
    /// Total commit depth of `HEAD` — a rough proxy for how much history each blame walks.
    pub commit_count: u64,
    /// Bucketed severity used to drive the UI warning and the auto-default.
    pub severity: AttributionSeverity,
    /// Whether attribution should default to on for this repo (false only for [`Heavy`]).
    ///
    /// [`Heavy`]: AttributionSeverity::Heavy
    pub recommend_attribution: bool,
    /// Rough wall-clock estimate for the blame pass, in seconds (order-of-magnitude only).
    pub estimated_seconds: u64,
    /// Number of git submodules declared in the super-repo's `.gitmodules` (0 when none).
    pub submodule_count: u64,
    /// Total commit depth across the super-repo **and** every submodule combined — i.e.
    /// [`Self::commit_count`] plus the sum of each submodule's own `HEAD` depth.
    pub combined_commit_count: u64,
    /// Currently checked-out branch (`refs/heads/<branch>` that `HEAD` points at), or the CI
    /// branch env fallback. `None` for a detached `HEAD` or a non-git path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// Files-per-second throughput assumed for the blame pass when estimating its duration. Derived
/// from real runs of the parallel blame path; deliberately conservative so the estimate errs high
/// rather than surprising the user. Only ever used for a human-facing "~N minutes" hint.
const BLAME_FILES_PER_SEC: u64 = 50;
/// At or above this many blameable files, attribution is treated as [`AttributionSeverity::Heavy`]
/// and defaulted off. Below [`ATTRIB_MODERATE_FILES`] it is [`Light`]; in between, [`Moderate`].
///
/// [`Light`]: AttributionSeverity::Light
/// [`Moderate`]: AttributionSeverity::Moderate
const ATTRIB_HEAVY_FILES: u64 = 10_000;
/// Lower bound of the [`AttributionSeverity::Moderate`] band (files).
const ATTRIB_MODERATE_FILES: u64 = 2_000;
/// A deep history makes each blame walk more commits; combined with a merely-moderate file count
/// it still adds up, so a repo past this commit depth is promoted one severity band.
const ATTRIB_DEEP_HISTORY_COMMITS: u64 = 50_000;

/// Estimate the attribution cost for `root` from git metadata alone. Best-effort and fast (two
/// `git` calls, no walk): a non-git path or any git failure yields a zero-cost, attribution-on
/// estimate so nothing is ever blocked. See [`AttributionEstimate`].
#[must_use]
pub fn estimate_attribution_cost(root: &Path) -> AttributionEstimate {
    if find_git_dir(root).is_none() {
        return AttributionEstimate {
            is_git: false,
            blameable_files: 0,
            commit_count: 0,
            severity: AttributionSeverity::Light,
            recommend_attribution: true,
            estimated_seconds: 0,
            submodule_count: 0,
            combined_commit_count: 0,
            branch: None,
        };
    }

    // One fast git call lists every tracked file, descending into submodule working trees. Count
    // only those whose name maps to a supported language — the exact set the blame pass touches.
    let overrides = std::collections::BTreeMap::new();
    let blameable_files = run_git_cmd(root, &["ls-files", "--recurse-submodules"])
        .map(|out| {
            out.lines()
                .filter(|line| {
                    !line.is_empty()
                        && detect_language(Path::new(line), None, &overrides, false).is_some()
                })
                .count() as u64
        })
        .unwrap_or(0);

    let commit_count = count_head_commits(root);

    // Sum each submodule's own commit depth so the UI can show "super-repo" vs. "everything
    // combined" commit totals. Best-effort and parallel — a submodule that isn't checked out
    // simply contributes 0.
    let submodules = detect_submodules(root);
    let submodule_commits = count_submodule_commits(root, &submodules);
    let combined_commit_count = commit_count.saturating_add(submodule_commits);

    let severity = classify_attribution_severity(blameable_files, commit_count);
    AttributionEstimate {
        is_git: true,
        blameable_files,
        commit_count,
        severity,
        recommend_attribution: severity != AttributionSeverity::Heavy,
        estimated_seconds: blameable_files.div_ceil(BLAME_FILES_PER_SEC),
        submodule_count: submodules.len() as u64,
        combined_commit_count,
        branch: current_branch(root),
    }
}

/// Best-effort name of the currently checked-out branch for `root`: the `refs/heads/<branch>` that
/// `HEAD` points at, falling back to the CI branch env var. `None` for a detached `HEAD` (where
/// `HEAD` is a bare SHA) or a non-git path. Cheap — one small file read, no `git` subprocess.
#[must_use]
pub fn current_branch(root: &Path) -> Option<String> {
    if let Some(git_dir) = find_git_dir(root)
        && let Ok(head) = fs::read_to_string(git_dir.join("HEAD"))
        && let Some(branch) = head.trim().strip_prefix("ref: ").and_then(|refname| {
            refname
                .strip_prefix("refs/heads/")
                .map(str::trim)
                .filter(|b| !b.is_empty())
        })
    {
        return Some(branch.to_string());
    }
    ci_branch_from_env()
}

/// `git rev-list --count HEAD` in `dir`, or 0 on any failure (empty/shallow/non-git).
fn count_head_commits(dir: &Path) -> u64 {
    run_git_cmd(dir, &["rev-list", "--count", "HEAD"])
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Sum of `HEAD` commit depth across every submodule working tree, counted in parallel. Returns 0
/// when there are no submodules. Best-effort: an unchecked-out or unreadable submodule adds 0.
fn count_submodule_commits(root: &Path, submodules: &[(String, PathBuf)]) -> u64 {
    let n = submodules.len();
    if n == 0 {
        return 0;
    }
    let thread_count = std::thread::available_parallelism()
        .map_or(DEFAULT_ANALYSIS_THREADS, |t| {
            t.get().min(MAX_ANALYSIS_THREADS)
        })
        .min(n);
    let next_index = AtomicUsize::new(0);

    let partials: Vec<u64> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(thread_count);
        for _ in 0..thread_count {
            handles.push(s.spawn(|| {
                let mut sum = 0u64;
                loop {
                    let i = next_index.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    sum = sum.saturating_add(count_head_commits(&root.join(&submodules[i].1)));
                }
                sum
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap_or(0)).collect()
    });
    partials.iter().sum()
}

/// Bucket a repo into an [`AttributionSeverity`] from its blameable-file count and commit depth.
/// Severity is driven primarily by file count (one blame subprocess per file dominates the cost),
/// then promoted one band when the history is very deep — a merely-moderate file count over a huge
/// history still adds up. Pure, so it is unit-tested directly without needing a git fixture.
#[must_use]
fn classify_attribution_severity(blameable_files: u64, commit_count: u64) -> AttributionSeverity {
    let base = if blameable_files >= ATTRIB_HEAVY_FILES {
        AttributionSeverity::Heavy
    } else if blameable_files >= ATTRIB_MODERATE_FILES {
        AttributionSeverity::Moderate
    } else {
        AttributionSeverity::Light
    };
    if commit_count < ATTRIB_DEEP_HISTORY_COMMITS {
        return base;
    }
    match base {
        AttributionSeverity::Light if blameable_files >= ATTRIB_MODERATE_FILES / 2 => {
            AttributionSeverity::Moderate
        }
        AttributionSeverity::Moderate => AttributionSeverity::Heavy,
        other => other,
    }
}

/// Accumulates raw git identities into deduplicated [`Author`]s keyed by normalized email.
#[derive(Default)]
struct AuthorResolver {
    authors: Vec<Author>,
    /// Normalized-email key → author index.
    key_to_id: HashMap<String, u32>,
    /// Parallel to `authors`: the set of raw identities already recorded, to avoid dup aliases.
    seen_aliases: Vec<HashSet<RawIdentity>>,
}

impl AuthorResolver {
    fn resolve(&mut self, ident: &RawIdentity) -> u32 {
        let key = normalize_email_key(ident);
        if let Some(&id) = self.key_to_id.get(&key) {
            if self.seen_aliases[id as usize].insert(ident.clone()) {
                self.authors[id as usize].aliases.push(ident.clone());
            }
            return id;
        }
        let id = self.authors.len() as u32;
        let canonical_name = if ident.name.trim().is_empty() {
            ident.email.clone()
        } else {
            ident.name.clone()
        };
        self.authors.push(Author {
            id,
            canonical_name,
            canonical_email: ident.email.clone(),
            aliases: vec![ident.clone()],
            counts: AuthorLineCounts::default(),
            commit_count: 0,
        });
        self.seen_aliases.push(HashSet::from([ident.clone()]));
        self.key_to_id.insert(key, id);
        id
    }

    /// Sort authors by code lines owned (descending), reassign stable ids, and remap the
    /// `author_id`s already stored on each `FileRecord::ownership` to match.
    fn finish(self, records: &mut [FileRecord]) -> Vec<Author> {
        let mut order: Vec<usize> = (0..self.authors.len()).collect();
        order.sort_by(|&a, &b| {
            self.authors[b]
                .counts
                .code_lines
                .cmp(&self.authors[a].counts.code_lines)
                .then_with(|| {
                    self.authors[a]
                        .canonical_name
                        .cmp(&self.authors[b].canonical_name)
                })
        });
        let mut remap = vec![0u32; self.authors.len()];
        for (new_id, &old) in order.iter().enumerate() {
            remap[old] = new_id as u32;
        }
        for rec in records.iter_mut() {
            if let Some(ownership) = rec.ownership.as_mut() {
                for entry in ownership.iter_mut() {
                    entry.author_id = remap[entry.author_id as usize];
                }
            }
        }
        let mut sorted: Vec<Author> = order.iter().map(|&old| self.authors[old].clone()).collect();
        for (new_id, author) in sorted.iter_mut().enumerate() {
            author.id = new_id as u32;
        }
        sorted
    }
}

/// The stable identity key used for the safe, high-confidence auto-merge: normalized email.
/// Same-email identities (differing only in display-name spelling/capitalization) collapse into
/// one author. Cross-email merges are deferred to the Phase-2 interactive step. When no usable
/// email is present the display name is used so unrelated anonymous commits don't all merge.
fn normalize_email_key(ident: &RawIdentity) -> String {
    let email = ident.email.trim().to_lowercase();
    if email.is_empty() || email == "not.committed.yet" || !email.contains('@') {
        return format!("name:{}", ident.name.trim().to_lowercase());
    }
    // Strip a `+tag` suffix from the local part (e.g. `user+work@host` → `user@host`).
    match email.split_once('@') {
        Some((local, domain)) => {
            let core = local.split('+').next().unwrap_or(local);
            format!("{core}@{domain}")
        }
        None => email,
    }
}

/// Run `git blame` on `rel` (relative to `root`) and return one raw identity per physical line,
/// in file order. `-w` ignores whitespace-only reblame and `-M` follows moves within the file so a
/// refactor doesn't misattribute ownership; the repo `.mailmap` is honoured by git. Returns an
/// empty vec on any failure (non-git path, shallow clone, unreadable file).
///
/// `-C` (cross-file copy detection) is deliberately *not* passed: it forces git to re-scan every
/// other file touched in each commit and is by far the most expensive blame flag — on a large repo
/// with submodules it turns a minutes-long pass into a tens-of-minutes one, while rarely changing
/// the dominant author. `-M` alone keeps intra-file move tracking, which is what matters for
/// "who last owns this line".
fn blame_line_identities(root: &Path, rel: &str) -> Vec<RawIdentity> {
    run_git_cmd(root, &["blame", "--line-porcelain", "-w", "-M", "--", rel])
        .map(|out| parse_blame_porcelain(&out))
        .unwrap_or_default()
}

/// Parse `git blame --line-porcelain` output into one [`RawIdentity`] per source line. In
/// line-porcelain mode the `author` / `author-mail` headers repeat for every line and each
/// block terminates with a TAB-prefixed content line.
fn parse_blame_porcelain(out: &str) -> Vec<RawIdentity> {
    let mut identities = Vec::new();
    let mut name = String::new();
    let mut email = String::new();
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("author ") {
            name = rest.trim().to_owned();
        } else if let Some(rest) = line.strip_prefix("author-mail ") {
            email = rest
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned();
        } else if line.starts_with('\t') {
            identities.push(RawIdentity {
                name: std::mem::take(&mut name),
                email: std::mem::take(&mut email),
            });
        }
    }
    identities
}

// ── Post-hoc author identity merging ─────────────────────────────────────────
//
// The attribution pass auto-merges only the high-confidence same-email case. Real repos also
// accumulate the *same person under different emails* (corporate login, personal address, a
// bare "First Last <first@laptop>"). `IdentityMap` lets an operator combine those identities
// after a scan — without re-running blame — by grouping their emails under one canonical name.

/// One operator-defined merge: several email identities that are actually one person.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthorMergeGroup {
    /// Display name for the merged contributor.
    pub canonical_name: String,
    /// Primary email for the merged contributor (also used as the group's stable key).
    pub canonical_email: String,
    /// Every email folded into this identity (lower-cased), including `canonical_email`.
    pub members: Vec<String>,
}

/// A persisted collection of [`AuthorMergeGroup`]s. Applied to a run's authors at display time.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IdentityMap {
    #[serde(default)]
    pub groups: Vec<AuthorMergeGroup>,
}

impl IdentityMap {
    /// Load from `path`, returning an empty map if the file is missing or unreadable (so a
    /// fresh install just has no merges).
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let Ok(path) = pathsafe::reject_traversal(path) else {
            return Self::default();
        };
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Persist to `path` as pretty JSON.
    ///
    /// # Errors
    /// Returns an error if the file cannot be written or serialization fails.
    pub fn save(&self, path: &Path) -> Result<()> {
        let path = pathsafe::reject_traversal(path)?;
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, json)
            .with_context(|| format!("failed to write identity map to {}", path.display()))
    }

    /// The group containing `email` (case-insensitive), if any.
    #[must_use]
    pub fn group_for(&self, email: &str) -> Option<&AuthorMergeGroup> {
        let key = email.trim().to_lowercase();
        self.groups.iter().find(|g| g.members.contains(&key))
    }

    /// Merge the given emails into a single identity. Any existing groups that overlap the
    /// selection are absorbed (so merging already-merged contributors just extends the group).
    /// `name` sets the canonical display name; when `None`, the first email is used. A merge of
    /// fewer than two distinct emails is a no-op.
    pub fn merge(&mut self, emails: &[String], name: Option<&str>) {
        let mut members: Vec<String> = emails
            .iter()
            .map(|e| e.trim().to_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        members.sort();
        members.dedup();
        if members.len() < 2 {
            return;
        }
        // Absorb any existing groups that overlap the selection.
        let mut absorbed: Vec<String> = Vec::new();
        self.groups.retain(|g| {
            if g.members.iter().any(|m| members.contains(m)) {
                absorbed.extend(g.members.iter().cloned());
                false
            } else {
                true
            }
        });
        members.extend(absorbed);
        members.sort();
        members.dedup();
        let canonical_email = members[0].clone();
        let canonical_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| canonical_email.clone(), ToString::to_string);
        self.groups.push(AuthorMergeGroup {
            canonical_name,
            canonical_email,
            members,
        });
    }

    /// Remove the group whose `canonical_email` matches (splitting it back into its originals).
    pub fn unmerge(&mut self, canonical_email: &str) {
        let key = canonical_email.trim().to_lowercase();
        self.groups
            .retain(|g| g.canonical_email.to_lowercase() != key);
    }

    /// Render the map as a git `.mailmap` file so the merges round-trip into git itself
    /// (`git shortlog`, `git blame --mailmap`, and future oxide-sloc scans all honour it).
    #[must_use]
    pub fn to_mailmap(&self) -> String {
        let mut out = String::from(
            "# Generated by oxide-sloc — maps alternate author emails to a canonical identity.\n",
        );
        for g in &self.groups {
            for member in &g.members {
                if *member == g.canonical_email.to_lowercase() {
                    continue;
                }
                out.push_str(&format!(
                    "{} <{}> <{}>\n",
                    g.canonical_name, g.canonical_email, member
                ));
            }
        }
        out
    }
}

/// Fold a run's authors according to `map`, in place: contributors whose email belongs to the
/// same merge group are combined (counts summed, aliases merged, per-file ownership remapped and
/// re-aggregated). Authors are re-sorted by code lines owned and re-indexed. A no-op when the map
/// is empty or the run has no authors.
pub fn apply_identity_map(run: &mut AnalysisRun, map: &IdentityMap) {
    if map.groups.is_empty() || run.authors.is_empty() {
        return;
    }
    let resolved = resolve_merge_keys(&run.authors, map);
    let (merged, old_to_new) = merge_authors(&run.authors, &resolved);
    fold_file_ownership(&mut run.per_file_records, &old_to_new);
    sort_and_reindex_authors(run, merged);
}

/// Resolve each existing author to a `(merge_key, canonical_name, canonical_email)` triple.
/// The key is the group's canonical email (lower-cased) when the author belongs to a merge group,
/// otherwise the author's own lower-cased email — so authors sharing a key collapse together.
fn resolve_merge_keys(authors: &[Author], map: &IdentityMap) -> Vec<(String, String, String)> {
    authors
        .iter()
        .map(|a| {
            map.group_for(&a.canonical_email).map_or_else(
                || {
                    (
                        a.canonical_email.to_lowercase(),
                        a.canonical_name.clone(),
                        a.canonical_email.clone(),
                    )
                },
                |g| {
                    (
                        g.canonical_email.to_lowercase(),
                        g.canonical_name.clone(),
                        g.canonical_email.clone(),
                    )
                },
            )
        })
        .collect()
}

/// Group old author indices by merge key (first-seen order), summing line counts and unioning
/// aliases into one `Author` per key. Returns the merged authors plus an `old_index -> new_id`
/// map used to remap per-file ownership.
fn merge_authors(
    authors: &[Author],
    resolved: &[(String, String, String)],
) -> (Vec<Author>, Vec<u32>) {
    let mut key_to_new: HashMap<String, u32> = HashMap::new();
    let mut merged: Vec<Author> = Vec::new();
    let mut old_to_new: Vec<u32> = vec![0; authors.len()];
    for (old_idx, (key, name, email)) in resolved.iter().enumerate() {
        let new_id = *key_to_new.entry(key.clone()).or_insert_with(|| {
            let id = merged.len() as u32;
            merged.push(Author {
                id,
                canonical_name: name.clone(),
                canonical_email: email.clone(),
                aliases: Vec::new(),
                counts: AuthorLineCounts::default(),
                commit_count: 0,
            });
            id
        });
        old_to_new[old_idx] = new_id;
        let src = &authors[old_idx];
        let dst = &mut merged[new_id as usize];
        dst.counts.add(&src.counts);
        dst.commit_count += src.commit_count;
        for alias in &src.aliases {
            if !dst.aliases.contains(alias) {
                dst.aliases.push(alias.clone());
            }
        }
    }
    (merged, old_to_new)
}

/// Remap and re-aggregate each file's ownership entries onto the merged author ids, in place.
fn fold_file_ownership(records: &mut [FileRecord], old_to_new: &[u32]) {
    for rec in records {
        if let Some(ownership) = rec.ownership.as_mut() {
            let mut by_new: HashMap<u32, AuthorLineCounts> = HashMap::new();
            for entry in ownership.iter() {
                let new_id = old_to_new[entry.author_id as usize];
                by_new.entry(new_id).or_default().add(&entry.counts);
            }
            let mut folded: Vec<FileOwnership> = by_new
                .into_iter()
                .map(|(author_id, counts)| FileOwnership { author_id, counts })
                .collect();
            folded.sort_by_key(|e| std::cmp::Reverse(e.counts.total_lines));
            *ownership = folded;
        }
    }
}

/// Sort merged authors by code lines owned (name as tiebreak), re-index them from 0, remap the
/// per-file ownership ids to match, and store the ordered list on `run.authors`.
fn sort_and_reindex_authors(run: &mut AnalysisRun, merged: Vec<Author>) {
    let mut order: Vec<usize> = (0..merged.len()).collect();
    order.sort_by(|&a, &b| {
        merged[b]
            .counts
            .code_lines
            .cmp(&merged[a].counts.code_lines)
            .then_with(|| merged[a].canonical_name.cmp(&merged[b].canonical_name))
    });
    let mut remap = vec![0u32; merged.len()];
    for (new_id, &old) in order.iter().enumerate() {
        remap[old] = new_id as u32;
    }
    for rec in &mut run.per_file_records {
        if let Some(ownership) = rec.ownership.as_mut() {
            for entry in ownership.iter_mut() {
                entry.author_id = remap[entry.author_id as usize];
            }
        }
    }
    let mut sorted: Vec<Author> = order.iter().map(|&old| merged[old].clone()).collect();
    for (new_id, author) in sorted.iter_mut().enumerate() {
        author.id = new_id as u32;
    }
    run.authors = sorted;
}

/// True for a GitHub per-user no-reply commit address
/// (`login@users.noreply.github.com` or `ID+login@users.noreply.github.com`).
fn is_github_noreply(email: &str) -> bool {
    email
        .trim()
        .to_lowercase()
        .ends_with("users.noreply.github.com")
}

/// Fold each GitHub `users.noreply.github.com` identity into a real-email identity of the same
/// person, matched by display name, keeping the real email as canonical. Repos routinely carry
/// both a contributor's private-email GitHub address and their real email, splitting one person
/// across two rows; this collapses them so the ownership view shows a single identity. Matching is
/// by normalized display name, so distinct bots/people (e.g. `copilot-swe-agent[bot]`) never
/// collapse into an unrelated author. Runs automatically at scan time and is a no-op when nothing
/// matches — the operator-driven [`apply_identity_map`] still handles arbitrary cross-account
/// merges on top.
///
/// Public so surfaces that load a previously-serialized run (scanned before this pass existed) can
/// apply it at render time without a re-scan; it is idempotent, so re-running on an already-merged
/// run is a no-op.
pub fn auto_merge_noreply_identities(run: &mut AnalysisRun) {
    if run.authors.len() < 2 {
        return;
    }
    // Real-email identity per normalized name. Authors arrive sorted by code lines owned, so the
    // first match is the dominant identity — the right merge target and canonical email/name.
    let mut real_by_name: HashMap<String, (String, String)> = HashMap::new();
    for a in &run.authors {
        if !is_github_noreply(&a.canonical_email) {
            real_by_name
                .entry(a.canonical_name.trim().to_lowercase())
                .or_insert_with(|| (a.canonical_email.clone(), a.canonical_name.clone()));
        }
    }
    if real_by_name.is_empty() {
        return;
    }
    let resolved: Vec<(String, String, String)> = run
        .authors
        .iter()
        .map(|a| {
            if is_github_noreply(&a.canonical_email)
                && let Some((email, name)) =
                    real_by_name.get(&a.canonical_name.trim().to_lowercase())
            {
                (email.to_lowercase(), name.clone(), email.clone())
            } else {
                (
                    a.canonical_email.to_lowercase(),
                    a.canonical_name.clone(),
                    a.canonical_email.clone(),
                )
            }
        })
        .collect();
    let (merged, old_to_new) = merge_authors(&run.authors, &resolved);
    if merged.len() == run.authors.len() {
        return; // nothing folded
    }
    fold_file_ownership(&mut run.per_file_records, &old_to_new);
    sort_and_reindex_authors(run, merged);
}

/// Return the name of the CI system if the process is running inside one.
fn detect_ci_system() -> Option<&'static str> {
    let ev = |k: &str| std::env::var(k).is_ok();
    let ev_true = |k: &str| std::env::var(k).as_deref() == Ok("true");
    if ev("JENKINS_URL") || ev("JENKINS_HOME") || ev("BUILD_URL") {
        return Some("Jenkins");
    }
    if ev_true("GITHUB_ACTIONS") {
        return Some("GitHub Actions");
    }
    if ev_true("GITLAB_CI") {
        return Some("GitLab CI");
    }
    if ev_true("CIRCLECI") {
        return Some("CircleCI");
    }
    if ev_true("TRAVIS") {
        return Some("Travis CI");
    }
    if ev_true("TF_BUILD") {
        return Some("Azure DevOps");
    }
    if ev("TEAMCITY_VERSION") {
        return Some("TeamCity");
    }
    None
}

/// Read the current branch name from well-known CI environment variables.
/// Called as a fallback when the git HEAD is detached (common in CI checkouts).
fn ci_branch_from_env() -> Option<String> {
    const VARS: &[&str] = &[
        "BRANCH_NAME",        // Jenkins Pipeline
        "GIT_BRANCH",         // Jenkins Freestyle (may carry "origin/<branch>")
        "GITHUB_REF_NAME",    // GitHub Actions
        "CI_COMMIT_BRANCH",   // GitLab CI
        "CIRCLE_BRANCH",      // CircleCI
        "TRAVIS_BRANCH",      // Travis CI
        "BUILD_SOURCEBRANCH", // Azure DevOps (may carry "refs/heads/<branch>")
    ];
    for &var in VARS {
        if let Ok(val) = std::env::var(var) {
            let val = val.trim();
            let val = val
                .strip_prefix("refs/heads/")
                .or_else(|| val.strip_prefix("origin/"))
                .unwrap_or(val);
            if !val.is_empty() && val != "HEAD" {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn get_current_username() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "unknown".to_string())
}

fn non_empty_env(var: &str) -> Option<String> {
    let v = std::env::var(var).ok()?;
    if v.is_empty() { None } else { Some(v) }
}

fn is_jenkins_env() -> bool {
    std::env::var("JENKINS_URL").is_ok()
        || std::env::var("JENKINS_HOME").is_ok()
        || std::env::var("BUILD_URL").is_ok()
}

fn get_hostname() -> String {
    // In CI environments prefer a human-readable agent/runner identifier over
    // whatever hostname the container was assigned.
    if is_jenkins_env()
        && let Some(n) = non_empty_env("NODE_NAME")
    {
        return n;
    }
    if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
        && let Some(r) = non_empty_env("RUNNER_NAME")
    {
        return r;
    }
    if std::env::var("GITLAB_CI").as_deref() == Ok("true")
        && let Some(r) = non_empty_env("CI_RUNNER_DESCRIPTION")
    {
        return r;
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()))
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Resolve which directories to actually walk under `root`.
///
/// With an empty `subdirs` list the only target is `root` itself (a whole-tree scan). Otherwise
/// each entry is joined onto `root` and must (a) be free of `..` traversal segments, (b) resolve to
/// an existing directory, and (c) stay inside `root` after canonicalization. Entries that fail any
/// check are dropped with a warning rather than aborting the run, so one bad `--subdir` does not
/// sink the others.
fn resolve_scan_targets(
    root: &Path,
    subdirs: &[String],
    warnings: &mut Vec<String>,
) -> Vec<PathBuf> {
    if subdirs.is_empty() {
        return vec![root.to_path_buf()];
    }

    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut targets = Vec::new();
    for sub in subdirs {
        let rel = Path::new(sub.trim());
        let Ok(safe_rel) = pathsafe::reject_traversal(rel) else {
            warnings.push(format!(
                "--subdir {sub:?} rejected: contains a `..` segment"
            ));
            continue;
        };
        let candidate = root.join(&safe_rel);
        // Check existence before canonicalizing: a missing path cannot be canonicalized and would
        // otherwise fail the containment check below with a misleading "outside the root" message.
        if !candidate.is_dir() {
            warnings.push(format!(
                "--subdir {sub:?} skipped: not a directory under the root"
            ));
            continue;
        }
        let resolved = candidate
            .canonicalize()
            .unwrap_or_else(|_| candidate.clone());
        if !resolved.starts_with(&canonical_root) {
            warnings.push(format!(
                "--subdir {sub:?} rejected: resolves outside the project root"
            ));
            continue;
        }
        targets.push(resolved);
    }
    targets
}

/// Walk a single directory subtree and collect file records into the output vectors.
///
/// `walk_start` is where the directory traversal begins; `rel_root` is the base that every
/// discovered file's `relative_path` is computed against. They are the same for a whole-root
/// scan, but differ when scanning a sub-folder of a project (`--subdir`): the walk starts at
/// `root/subdir` while paths stay anchored at the project root so git ops line up.
#[allow(clippy::too_many_arguments)]
fn walk_root(
    walk_start: &Path,
    rel_root: &Path,
    config: &AppConfig,
    include_globs: Option<&GlobSet>,
    exclude_globs: Option<&GlobSet>,
    enabled_languages: Option<&BTreeSet<Language>>,
    seen_paths: &mut HashSet<PathBuf>,
    analyzed: &mut Vec<FileRecord>,
    skipped: &mut Vec<FileRecord>,
    warnings: &mut Vec<String>,
    cancel: Option<&AtomicBool>,
    progress: Option<&ProgressCounters>,
) -> Result<()> {
    let mut builder = WalkBuilder::new(walk_start);
    builder
        .follow_links(config.discovery.follow_symlinks)
        .hidden(config.discovery.ignore_hidden_files)
        .ignore(config.discovery.honor_ignore_files)
        .parents(config.discovery.honor_ignore_files)
        .git_ignore(config.discovery.honor_ignore_files)
        .git_global(config.discovery.honor_ignore_files)
        .git_exclude(config.discovery.honor_ignore_files);

    let paths = collect_walk_paths(&builder, seen_paths, warnings);
    if paths.is_empty() {
        return Ok(());
    }

    if let Some(p) = progress {
        p.files_total.fetch_add(paths.len(), Ordering::Relaxed);
    }

    let chunk_results = run_parallel_analysis(
        &paths,
        rel_root,
        config,
        include_globs,
        exclude_globs,
        enabled_languages,
        cancel,
        progress,
    )?;
    merge_chunk_results(chunk_results, analyzed, skipped, warnings)
}

fn collect_walk_paths(
    builder: &WalkBuilder,
    seen_paths: &mut HashSet<PathBuf>,
    warnings: &mut Vec<String>,
) -> Vec<PathBuf> {
    // build_parallel() walks the directory tree across multiple threads (work-stealing
    // internally), which is meaningfully faster for deeply nested repos with many directories.
    // We collect results via an MPSC channel so each walker thread sends without contention.
    let (tx, rx) = std::sync::mpsc::channel::<std::result::Result<PathBuf, String>>();

    builder.build_parallel().run(|| {
        let tx = tx.clone();
        Box::new(move |entry| {
            match entry {
                Err(e) => {
                    let _ = tx.send(Err(format!("discovery warning: {e}")));
                }
                Ok(e) => {
                    let path = e.into_path();
                    if !path.is_dir() {
                        let _ = tx.send(Ok(path));
                    }
                }
            }
            ignore::WalkState::Continue
        })
    });

    // Drop the sender that the outer scope holds; the per-thread clones were dropped when
    // run() returned (all threads finished). Dropping this last sender closes the channel.
    drop(tx);

    rx.into_iter()
        .filter_map(|msg| match msg {
            Ok(path) => {
                if seen_paths.insert(path.clone()) {
                    Some(path)
                } else {
                    None
                }
            }
            Err(warn) => {
                warnings.push(warn);
                None
            }
        })
        .collect()
}

/// Inner work loop executed by each analysis thread.
#[allow(clippy::too_many_arguments)]
fn worker_loop(
    paths: &[PathBuf],
    root: &Path,
    config: &AppConfig,
    include_globs: Option<&GlobSet>,
    exclude_globs: Option<&GlobSet>,
    enabled_languages: Option<&BTreeSet<Language>>,
    cancel: Option<&AtomicBool>,
    next_index: &AtomicUsize,
    files_done: Option<&AtomicUsize>,
) -> Vec<Result<Option<FileRecord>>> {
    let mut results = Vec::new();
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            results.push(Err(anyhow::anyhow!("analysis cancelled")));
            break;
        }
        let i = next_index.fetch_add(1, Ordering::Relaxed);
        if i >= paths.len() {
            break;
        }
        results.push(analyze_candidate_file(
            &paths[i],
            root,
            config,
            include_globs,
            exclude_globs,
            enabled_languages,
        ));
        if let Some(fd) = files_done {
            fd.fetch_add(1, Ordering::Relaxed);
        }
    }
    results
}

#[allow(clippy::too_many_arguments)]
fn run_parallel_analysis(
    paths: &[PathBuf],
    root: &Path,
    config: &AppConfig,
    include_globs: Option<&GlobSet>,
    exclude_globs: Option<&GlobSet>,
    enabled_languages: Option<&BTreeSet<Language>>,
    cancel: Option<&AtomicBool>,
    progress: Option<&ProgressCounters>,
) -> Result<Vec<Vec<Result<Option<FileRecord>>>>> {
    let thread_count = std::thread::available_parallelism().map_or(DEFAULT_ANALYSIS_THREADS, |n| {
        n.get().min(MAX_ANALYSIS_THREADS)
    });
    // Shared work-queue index: each thread atomically claims the next path to process.
    // This eliminates static-chunk load imbalance — threads that finish early immediately
    // pick up more work instead of sitting idle while one overloaded chunk finishes.
    let next_index = AtomicUsize::new(0);
    let files_done: Option<&AtomicUsize> = progress.map(|p| p.files_done.as_ref());

    std::thread::scope(|s| -> Result<Vec<Vec<Result<Option<FileRecord>>>>> {
        // IMPORTANT: collect ALL handles before joining any of them.
        // A lazy spawn-then-join chain would serialize threads one at a time.
        let mut handles = Vec::with_capacity(thread_count);
        for _ in 0..thread_count {
            handles.push(s.spawn(|| {
                worker_loop(
                    paths,
                    root,
                    config,
                    include_globs,
                    exclude_globs,
                    enabled_languages,
                    cancel,
                    &next_index,
                    files_done,
                )
            }));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .map_err(|_| anyhow::anyhow!("analysis thread panicked"))
            })
            .collect()
    })
}

fn merge_chunk_results(
    chunk_results: Vec<Vec<Result<Option<FileRecord>>>>,
    analyzed: &mut Vec<FileRecord>,
    skipped: &mut Vec<FileRecord>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    for chunk in chunk_results {
        for result in chunk {
            if let Some(record) = result? {
                push_record(record, analyzed, skipped, warnings);
            }
        }
    }
    Ok(())
}

/// Label each analyzed file with its submodule and build per-submodule summaries.
fn process_submodules(config: &AppConfig, analyzed: &mut [FileRecord]) -> Vec<SubmoduleSummary> {
    let root = config.discovery.root_paths[0]
        .canonicalize()
        .unwrap_or_else(|_| config.discovery.root_paths[0].clone());
    let submodules = detect_submodules(&root);
    if submodules.is_empty() {
        return Vec::new();
    }

    for file in analyzed.iter_mut() {
        for (name, sub_path) in &submodules {
            let prefix = sub_path.to_string_lossy().replace('\\', "/");
            let rel = &file.relative_path;
            if rel == &prefix || rel.starts_with(&format!("{prefix}/")) {
                file.submodule = Some(name.clone());
                break;
            }
        }
    }

    build_submodule_summaries(analyzed, &submodules, &root)
}

/// Compute Basic COCOMO I cost estimate from total code SLOC.
#[allow(clippy::cast_precision_loss)] // COCOMO formula: line counts at f64 precision are sufficient
fn compute_cocomo(code_lines: u64, mode: CocomoMode) -> CocomoEstimate {
    let ksloc = code_lines as f64 / 1_000.0;
    let (a, b, c, d): (f64, f64, f64, f64) = match mode {
        CocomoMode::Organic => (2.4, 1.05, 2.5, 0.38),
        CocomoMode::SemiDetached => (3.0, 1.12, 2.5, 0.35),
        CocomoMode::Embedded => (3.6, 1.20, 2.5, 0.32),
    };
    let effort = a * ksloc.powf(b);
    let duration = c * effort.powf(d);
    let avg_staff = if duration > 0.0 {
        effort / duration
    } else {
        0.0
    };
    // Round to 2 decimal places for readability.
    CocomoEstimate {
        mode,
        ksloc: (ksloc * 100.0).round() / 100.0,
        effort_person_months: (effort * 100.0).round() / 100.0,
        duration_months: (duration * 100.0).round() / 100.0,
        avg_staff: (avg_staff * 100.0).round() / 100.0,
    }
}

/// Collect ULOC hashes across all analyzed files, compute ULOC and `DRYness`.
#[allow(clippy::cast_precision_loss)] // DRYness is a display percentage; f32 precision is adequate
fn compute_uloc(analyzed: &[FileRecord]) -> (u64, Option<f32>) {
    use std::collections::HashSet as StdHashSet;
    let mut unique: StdHashSet<u64> = StdHashSet::new();
    let mut total_code: u64 = 0;
    for record in analyzed {
        total_code += record.effective_counts.code_lines;
        for &hash in &record.raw_line_categories.code_line_hashes {
            unique.insert(hash);
        }
    }
    let uloc = unique.len() as u64;
    let dryness = if total_code > 0 {
        Some((uloc as f32 / total_code as f32) * 100.0)
    } else {
        None
    };
    (uloc, dryness)
}

/// Group files by content hash and return groups of duplicates (relative paths).
/// Only groups with ≥ 2 files are returned.
fn find_duplicate_groups(analyzed: &[FileRecord]) -> Vec<Vec<String>> {
    let mut by_hash: std::collections::HashMap<u64, Vec<&str>> = std::collections::HashMap::new();
    for record in analyzed {
        if record.content_hash != 0 {
            by_hash
                .entry(record.content_hash)
                .or_default()
                .push(&record.relative_path);
        }
    }
    let mut groups: Vec<Vec<String>> = by_hash
        .into_values()
        .filter(|v| v.len() >= 2)
        .map(|v| {
            let mut paths: Vec<String> = v.into_iter().map(str::to_owned).collect();
            paths.sort();
            paths
        })
        .collect();
    groups.sort_by(|a, b| a[0].cmp(&b[0]));
    groups
}

/// Assemble the final `AnalysisRun` from collected records and metadata.
// Progress + cancel are threaded in so the long attribution pass can report live progress and
// abort promptly; folding them into a struct would add indirection without real clarity.
#[allow(clippy::too_many_arguments)]
fn assemble_run(
    config: &AppConfig,
    runtime_mode: &str,
    mut analyzed: Vec<FileRecord>,
    skipped: Vec<FileRecord>,
    warnings: Vec<String>,
    submodule_summaries: Vec<SubmoduleSummary>,
    progress: Option<&ProgressCounters>,
    cancel: Option<&AtomicBool>,
) -> AnalysisRun {
    set_progress_phase(progress, "Computing metrics");
    let summary = build_summary(&analyzed, &skipped);
    let language_summaries = build_language_summaries(&analyzed);
    let col_threshold = config.analysis.style_col_threshold;
    let style_summary = build_style_summary(&analyzed, col_threshold);

    // Compute ULOC, DRYness, duplicates, and COCOMO from the aggregated records.
    let (uloc, dryness_pct) = compute_uloc(&analyzed);
    let duplicate_groups = find_duplicate_groups(&analyzed);
    let cocomo = if summary.code_lines > 0 {
        Some(compute_cocomo(summary.code_lines, CocomoMode::Organic))
    } else {
        None
    };

    let first_root = config
        .discovery
        .root_paths
        .first()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()));
    let git = first_root
        .as_deref()
        .map(detect_git_for_run)
        .unwrap_or_default();

    // Per-file git activity for the hotspots view (on by default, single `git log` pass,
    // best-effort). A window of 0 (or None) disables it; a non-git path yields an empty result.
    let activity_window = config.analysis.activity_window_days.unwrap_or(0);
    let mut branch_activity = None;
    if let (true, Some(root)) = (activity_window > 0, first_root.as_deref()) {
        set_progress_phase(progress, "Reading git history");
        apply_file_activity(root, activity_window, &mut analyzed);
        // One extra `git log --merges` pass to classify the *kind* of work merged in the window
        // by branch-name prefix. Best-effort and shares the same window gate as the activity pass.
        branch_activity = detect_branch_activity(root, activity_window);
    }

    // Per-author code-ownership attribution (opt-in: one `git blame` per file). Best-effort —
    // a non-git path or blame failure yields an empty author list and leaves records untouched.
    let authors = if config.analysis.attribution {
        first_root
            .as_deref()
            .map(|root| {
                let mut authors = attribute_ownership(root, &mut analyzed, progress, cancel);
                // One extra metadata-only history walk to attach per-author commit counts.
                attach_commit_counts(root, &mut authors);
                authors
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let now = Utc::now();
    let run_id = {
        let rand_suffix = Uuid::new_v4().simple().to_string();
        format!("{}-{}", now.format("%Y%m%d-%H%M"), rand_suffix)
    };

    let mut run = AnalysisRun {
        tool: ToolMetadata {
            name: "sloc".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            run_id,
            timestamp_utc: now,
        },
        environment: EnvironmentMetadata {
            operating_system: std::env::consts::OS.into(),
            architecture: std::env::consts::ARCH.into(),
            runtime_mode: runtime_mode.into(),
            initiator_username: get_current_username(),
            initiator_hostname: get_hostname(),
            ci_name: if is_jenkins_env() {
                Some(format!("Jenkins\t{}", get_hostname()))
            } else {
                detect_ci_system().map(str::to_string)
            },
        },
        effective_configuration: config.clone(),
        input_roots: config
            .discovery
            .root_paths
            .iter()
            .map(|p| path_to_string(p))
            .collect(),
        summary_totals: summary,
        totals_by_language: language_summaries,
        per_file_records: analyzed,
        skipped_file_records: skipped,
        warnings,
        submodule_summaries,
        git_commit_short: git.commit_short,
        git_commit_long: git.commit_long,
        git_branch: git.branch,
        git_commit_author: git.author,
        git_tags: git.tags,
        git_nearest_tag: git.nearest_tag,
        git_commit_date: git.commit_date,
        git_remote_url: git.remote_url,
        style_summary,
        cocomo,
        uloc,
        dryness_pct,
        duplicate_groups,
        duplicates_excluded: 0,
        authors,
        coverage_diagnostics: None,
        branch_activity,
    };
    // Collapse GitHub no-reply aliases into the same person's real-email identity before the run
    // is serialized, so every downstream surface (HTML report, web, JSON, MCP) sees one identity.
    auto_merge_noreply_identities(&mut run);
    run
}

/// Attach per-file git activity (commit count + last-change date) for the hotspots view, in place.
/// A single `git log` pass over `root`; best-effort — an empty result (non-git path, or no history
/// within `window_days`) leaves every record untouched.
fn apply_file_activity(root: &Path, window_days: u32, analyzed: &mut [FileRecord]) {
    let activity = detect_file_activity(root, window_days);
    if activity.is_empty() {
        return;
    }
    for rec in analyzed {
        if let Some((count, date)) = activity.get(&rec.relative_path) {
            rec.commit_count = Some(*count);
            rec.last_commit_date.clone_from(date);
        }
    }
}

/// # Errors
///
/// Returns an error if the config is invalid, root paths cannot be walked, or any file
/// analysis step fails in a way that cannot be recovered from.
#[allow(clippy::too_many_lines)]
pub fn analyze(
    config: &AppConfig,
    runtime_mode: &str,
    cancel: Option<&AtomicBool>,
    progress: Option<&ProgressCounters>,
) -> Result<AnalysisRun> {
    config.validate()?;

    if config.discovery.root_paths.is_empty() {
        anyhow::bail!("no input paths were provided");
    }

    let include_globs = compile_globset(&config.discovery.include_globs)?;
    let exclude_globs = compile_globset(&config.discovery.exclude_globs)?;
    let enabled_languages = parse_enabled_languages(&config.analysis.enabled_languages)?;

    let mut analyzed = Vec::new();
    let mut skipped = Vec::new();
    let mut warnings = Vec::new();
    let mut seen_paths = HashSet::new();

    for root in &config.discovery.root_paths {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            anyhow::bail!("analysis cancelled");
        }

        let root = root.canonicalize().unwrap_or_else(|_| root.clone());

        if root.is_file() {
            if let Some(record) = analyze_candidate_file(
                &root,
                root.parent().unwrap_or_else(|| Path::new(".")),
                config,
                include_globs.as_ref(),
                exclude_globs.as_ref(),
                enabled_languages.as_ref(),
            )? {
                push_record(record, &mut analyzed, &mut skipped, &mut warnings);
            }
            continue;
        }

        let layout = detect_repository_layout(&root);
        if layout.has_multiple_repos() {
            warnings.push(format_multi_repo_warning(&layout));
        }

        // Resolve the sub-folders to walk. With no `scan_subdirs` this is just the root itself
        // (whole-tree scan). Otherwise every walk starts inside a requested sub-folder while the
        // relative-path base stays the project root, so git ops and reported paths line up.
        for walk_start in resolve_scan_targets(&root, &config.discovery.scan_subdirs, &mut warnings)
        {
            walk_root(
                &walk_start,
                &root,
                config,
                include_globs.as_ref(),
                exclude_globs.as_ref(),
                enabled_languages.as_ref(),
                &mut seen_paths,
                &mut analyzed,
                &mut skipped,
                &mut warnings,
                cancel,
                progress,
            )?;
        }
    }

    analyzed.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    skipped.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    // Submodule detection: label each file with its submodule and build per-submodule summaries.
    let submodule_summaries = if config.discovery.submodule_breakdown {
        set_progress_phase(progress, "Summarizing submodules");
        process_submodules(config, &mut analyzed)
    } else {
        Vec::new()
    };

    let coverage_diagnostics = attach_coverage(config, &mut analyzed, &mut warnings);

    let mut run = assemble_run(
        config,
        runtime_mode,
        analyzed,
        skipped,
        warnings,
        submodule_summaries,
        progress,
        cancel,
    );
    run.coverage_diagnostics = coverage_diagnostics;
    Ok(run)
}

/// Attach per-file coverage from a resolved coverage file and report an ingestion diagnostic.
///
/// Returns `None` when no coverage file was supplied at all, and `Some(CoverageDiagnostics)`
/// describing the outcome (read error / parsed-no-entries / no-match / matched) when a file was
/// resolved — so downstream surfaces can tell an ingestion problem from a missing-coverage build.
fn attach_coverage(
    config: &AppConfig,
    analyzed: &mut [FileRecord],
    warnings: &mut Vec<String>,
) -> Option<CoverageDiagnostics> {
    let cov_path = coverage::resolve_coverage_file(config.analysis.coverage_file.as_deref())?;
    let resolved_path = cov_path.display().to_string();
    tracing::debug!(path = %resolved_path, "loading coverage file");
    match fs::read_to_string(&cov_path) {
        Ok(content) => {
            let cov_map = coverage::parse_coverage_auto(&cov_path, &content);
            let mut matched: u32 = 0;
            let mut unmatched: u32 = 0;
            for record in analyzed.iter_mut() {
                record.coverage =
                    coverage::lookup_coverage(&cov_map, &record.relative_path).cloned();
                if record.coverage.is_some() {
                    matched += 1;
                } else {
                    unmatched += 1;
                }
            }
            let entries_parsed = cov_map.len();
            tracing::debug!(
                path = %resolved_path,
                coverage_entries = entries_parsed,
                files_matched = matched,
                files_unmatched = unmatched,
                "coverage attached"
            );
            let (outcome, detail) = if entries_parsed == 0 {
                (
                    CoverageOutcome::ParsedNoEntries,
                    "coverage file parsed to zero entries — check the file format (LCOV, \
                     Cobertura XML, or JaCoCo XML are supported)"
                        .to_string(),
                )
            } else if matched == 0 {
                tracing::warn!(
                    path = %resolved_path,
                    "coverage file loaded but no source files could be matched — check that paths in the coverage report match the scanned directory"
                );
                (
                    CoverageOutcome::NoMatch,
                    format!(
                        "parsed {entries_parsed} coverage entries but none matched the scanned \
                         source paths — check that the coverage report's file paths line up with \
                         the scanned directory"
                    ),
                )
            } else {
                (CoverageOutcome::Matched, String::new())
            };
            Some(CoverageDiagnostics {
                resolved_path,
                outcome,
                entries_parsed,
                files_matched: matched,
                files_unmatched: unmatched,
                detail,
            })
        }
        Err(e) => {
            tracing::warn!(path = %resolved_path, error = %e, "coverage file could not be read");
            warnings.push(format!(
                "coverage file '{resolved_path}' could not be read: {e}"
            ));
            Some(CoverageDiagnostics {
                resolved_path,
                outcome: CoverageOutcome::ReadError,
                entries_parsed: 0,
                files_matched: 0,
                files_unmatched: 0,
                detail: e.to_string(),
            })
        }
    }
}

fn push_record(
    record: FileRecord,
    analyzed: &mut Vec<FileRecord>,
    skipped: &mut Vec<FileRecord>,
    warnings: &mut Vec<String>,
) {
    warnings.extend(
        record
            .warnings
            .iter()
            .map(|warning| format!("{}: {warning}", record.relative_path)),
    );

    match record.status {
        FileStatus::AnalyzedExact | FileStatus::AnalyzedBestEffort => analyzed.push(record),
        _ => skipped.push(record),
    }
}

/// Convenience wrapper: build a boxed `Skip` outcome with a single-item warning message.
#[inline]
fn skip_with_reason(
    path: &Path,
    root: &Path,
    size: u64,
    reason: impl Into<String>,
) -> MetadataPolicyOutcome {
    MetadataPolicyOutcome::Skip(Box::new(skipped_record(
        path,
        root,
        size,
        FileStatus::SkippedByPolicy,
        vec![reason.into()],
    )))
}

/// Apply metadata-level policy checks (symlink, name, dir exclusion, size, globs, lockfile).
/// Returns `Skip(record)` to skip, `Exclude` to omit from output entirely (include-glob miss),
/// or `Continue` to proceed to content checks.
#[allow(clippy::too_many_arguments)]
fn check_metadata_policy(
    path: &Path,
    root: &Path,
    relative_path: &str,
    metadata: &fs::Metadata,
    config: &AppConfig,
    include_globs: Option<&GlobSet>,
    exclude_globs: Option<&GlobSet>,
) -> MetadataPolicyOutcome {
    let size = metadata.len();

    if metadata.file_type().is_symlink() && !config.discovery.follow_symlinks {
        return skip_with_reason(path, root, size, "symlink skipped by policy");
    }
    if file_name_eq(path, ".gitignore") {
        return skip_with_reason(path, root, size, ".gitignore is always excluded");
    }
    if is_excluded_dir_path(path, &config.discovery.excluded_directories) {
        return skip_with_reason(path, root, size, "path matched excluded directory setting");
    }
    if size > config.discovery.max_file_size_bytes {
        return skip_with_reason(
            path,
            root,
            size,
            format!(
                "file exceeded max_file_size_bytes ({})",
                config.discovery.max_file_size_bytes
            ),
        );
    }
    if let Some(globs) = include_globs
        && !globs.is_match(Path::new(relative_path))
        && !globs.is_match(path)
    {
        return MetadataPolicyOutcome::Exclude;
    }
    if let Some(globs) = exclude_globs
        && (globs.is_match(Path::new(relative_path)) || globs.is_match(path))
    {
        return skip_with_reason(path, root, size, "path matched exclude glob");
    }
    if is_known_lockfile(path) && !config.analysis.include_lockfiles {
        return skip_with_reason(path, root, size, "lockfile skipped by default policy");
    }

    MetadataPolicyOutcome::Continue
}

struct ContentPolicyResult {
    vendor: bool,
    generated: bool,
    minified: bool,
    skip_record: Option<FileRecord>,
}

/// Apply content-level policy checks (vendor, generated, minified).
/// `skip_record` is `Some` when the file should be skipped.
fn check_content_policy(
    path: &Path,
    root: &Path,
    size_bytes: u64,
    bytes: &[u8],
    config: &AppConfig,
) -> ContentPolicyResult {
    let vendor = is_vendor_path(path);
    if vendor && config.analysis.vendor_directory_detection {
        return ContentPolicyResult {
            vendor,
            generated: false,
            minified: false,
            skip_record: Some(skipped_record(
                path,
                root,
                size_bytes,
                FileStatus::SkippedByPolicy,
                vec!["vendor file skipped by policy".into()],
            )),
        };
    }

    let generated = config.analysis.generated_file_detection && looks_generated(path, bytes);
    if generated {
        return ContentPolicyResult {
            vendor,
            generated,
            minified: false,
            skip_record: Some(skipped_record(
                path,
                root,
                size_bytes,
                FileStatus::SkippedByPolicy,
                vec!["generated file skipped by policy".into()],
            )),
        };
    }

    let minified = config.analysis.minified_file_detection && looks_minified(path, bytes);
    if minified {
        return ContentPolicyResult {
            vendor,
            generated,
            minified,
            skip_record: Some(skipped_record(
                path,
                root,
                size_bytes,
                FileStatus::SkippedByPolicy,
                vec!["minified file skipped by policy".into()],
            )),
        };
    }

    ContentPolicyResult {
        vendor,
        generated,
        minified,
        skip_record: None,
    }
}

/// Decode file bytes to a UTF-8 string, handling binary detection and decode failures.
fn decode_file_contents(
    path: &Path,
    root: &Path,
    size_bytes: u64,
    bytes: &[u8],
    config: &AppConfig,
) -> Result<Option<(String, String, Vec<String>)>> {
    if is_binary(bytes) {
        return match config.analysis.binary_file_behavior {
            BinaryFileBehavior::Skip => Ok(None),
            BinaryFileBehavior::Fail => {
                anyhow::bail!("binary file encountered: {}", path.display())
            }
        };
    }

    match decode_bytes(bytes) {
        Ok(result) => Ok(Some(result)),
        Err(err) => match config.analysis.decode_failure_behavior {
            FailureBehavior::WarnSkip => {
                // Caller will handle the None as a SkippedDecodeError record.
                // We use a sentinel: return Ok(None) but encode the error into a field.
                // Instead, propagate as a skipped record via the caller.
                let _ = (path, root, size_bytes); // suppress unused warnings
                Err(anyhow::anyhow!("__decode_warn__: {err}"))
            }
            FailureBehavior::Fail => {
                anyhow::bail!("decode failure for {}: {err}", path.display())
            }
        },
    }
}

/// Result of resolving a candidate file's language: either a concrete language or a pre-built
/// skipped `FileRecord` (unsupported/undetected, or disabled by the enabled-languages policy).
enum LanguageOutcome {
    Resolved(Language),
    Skip(Box<FileRecord>),
}

/// Detect the file's language, apply the `.h` C→C++ reclassification, and enforce the
/// enabled-languages policy. Returns `LanguageOutcome::Skip` (with the ready-to-return record)
/// when the language is undetected/unsupported or disabled by configuration.
fn resolve_language(
    path: &Path,
    root: &Path,
    size_bytes: u64,
    text: &str,
    config: &AppConfig,
    enabled_languages: Option<&BTreeSet<Language>>,
) -> LanguageOutcome {
    let first_line = text.lines().next();
    let language = detect_language(
        path,
        first_line,
        &config.analysis.extension_overrides,
        config.analysis.shebang_detection,
    );

    let Some(mut language) = language else {
        return LanguageOutcome::Skip(Box::new(skipped_record(
            path,
            root,
            size_bytes,
            FileStatus::SkippedUnsupported,
            vec!["unsupported or undetected language".into()],
        )));
    };

    // The `.h` extension is ambiguous between C and C++; `detect_language` defaults it to C.
    // Reclassify as C++ when the file uses C++-only constructs (namespaces, classes, templates,
    // `std::`, …) so class/namespace and class-typed function signatures are counted correctly.
    if language == Language::C
        && path.extension().and_then(|e| e.to_str()) == Some("h")
        && sloc_languages::looks_like_cpp(text)
    {
        language = Language::Cpp;
    }

    if let Some(enabled) = enabled_languages
        && !enabled.contains(&language)
    {
        return LanguageOutcome::Skip(Box::new(skipped_record(
            path,
            root,
            size_bytes,
            FileStatus::SkippedByPolicy,
            vec![format!(
                "language {} disabled by configuration",
                language.display_name()
            )],
        )));
    }

    LanguageOutcome::Resolved(language)
}

#[allow(clippy::too_many_lines)]
fn analyze_candidate_file(
    path: &Path,
    root: &Path,
    config: &AppConfig,
    include_globs: Option<&GlobSet>,
    exclude_globs: Option<&GlobSet>,
    enabled_languages: Option<&BTreeSet<Language>>,
) -> Result<Option<FileRecord>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) => {
            return Ok(Some(skipped_record(
                path,
                root,
                0,
                FileStatus::ErrorInternal,
                vec![format!("failed to read metadata: {err}")],
            )));
        }
    };

    let relative_path = relative_path_string(path, root);

    // Metadata-level policy checks.
    match check_metadata_policy(
        path,
        root,
        &relative_path,
        &metadata,
        config,
        include_globs,
        exclude_globs,
    ) {
        MetadataPolicyOutcome::Skip(record) => return Ok(Some(*record)),
        MetadataPolicyOutcome::Exclude => return Ok(None),
        MetadataPolicyOutcome::Continue => {}
    }

    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            return Ok(Some(skipped_record(
                path,
                root,
                metadata.len(),
                FileStatus::ErrorInternal,
                vec![format!("failed to read file: {err}")],
            )));
        }
    };

    // Content-level policy checks (vendor, generated, minified).
    let content_policy = check_content_policy(path, root, metadata.len(), &bytes, config);
    if let Some(record) = content_policy.skip_record {
        return Ok(Some(record));
    }
    let (vendor, generated, minified) = (
        content_policy.vendor,
        content_policy.generated,
        content_policy.minified,
    );

    // Decode content, handling binary and decode failures.
    let (text, encoding, decode_warnings) =
        match decode_file_contents(path, root, metadata.len(), &bytes, config) {
            Ok(Some(result)) => result,
            Ok(None) => {
                return Ok(Some(skipped_record(
                    path,
                    root,
                    metadata.len(),
                    FileStatus::SkippedBinary,
                    vec!["binary file skipped by default".into()],
                )));
            }
            Err(err) => {
                let msg = err.to_string();
                if let Some(warn_msg) = msg.strip_prefix("__decode_warn__: ") {
                    return Ok(Some(skipped_record(
                        path,
                        root,
                        metadata.len(),
                        FileStatus::SkippedDecodeError,
                        vec![warn_msg.to_string()],
                    )));
                }
                return Err(err);
            }
        };

    let language =
        match resolve_language(path, root, metadata.len(), &text, config, enabled_languages) {
            LanguageOutcome::Resolved(language) => language,
            LanguageOutcome::Skip(record) => return Ok(Some(*record)),
        };

    let style_scope = match config.analysis.style_lang_scope.as_str() {
        "c_family" => StyleLangScope::CFamilyOnly,
        _ => StyleLangScope::All,
    };
    let ieee_opts = AnalysisOptions {
        blank_in_block_comment_as_comment: config.analysis.blank_in_block_comment_policy
            == BlankInBlockCommentPolicy::CountAsComment,
        collapse_continuation_lines: config.analysis.continuation_line_policy
            == ContinuationLinePolicy::CollapseToLogical,
        enable_style: config.analysis.style_analysis_enabled,
        style_lang_scope: style_scope,
    };
    let analysis = analyze_text(language, &text, ieee_opts);
    let effective_counts = compute_effective_counts(
        &analysis.raw,
        config.analysis.mixed_line_policy,
        config.analysis.python_docstrings_as_comments,
        config.analysis.count_compiler_directives,
    );

    let mut warnings = decode_warnings;
    warnings.extend(analysis.warnings.clone());

    // Compute a fast 64-bit content fingerprint for duplicate-file detection.
    let content_hash = {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        bytes.hash(&mut h);
        h.finish()
    };

    // Extract fields from analysis.raw before it is moved into FileRecord.
    let cyclomatic_complexity = if analysis.raw.cyclomatic_complexity > 0 {
        Some(analysis.raw.cyclomatic_complexity)
    } else {
        None
    };
    let lsloc = analysis.raw.lsloc;

    Ok(Some(FileRecord {
        path: path_to_string(path),
        relative_path,
        language: Some(language),
        size_bytes: metadata.len(),
        detected_encoding: Some(encoding),
        raw_line_categories: analysis.raw,
        effective_counts,
        status: match analysis.parse_mode {
            ParseMode::Lexical => FileStatus::AnalyzedExact,
            ParseMode::LexicalBestEffort => FileStatus::AnalyzedBestEffort,
        },
        warnings,
        generated,
        minified,
        vendor,
        parse_mode: Some(analysis.parse_mode),
        submodule: None,
        coverage: None,
        style_analysis: analysis.style_analysis,
        cyclomatic_complexity,
        lsloc,
        commit_count: None,
        last_commit_date: None,
        ownership: None,
        content_hash,
    }))
}

const fn compute_effective_counts(
    raw: &RawLineCounts,
    mixed_line_policy: MixedLinePolicy,
    python_docstrings_as_comments: bool,
    count_compiler_directives: bool,
) -> EffectiveCounts {
    let mut effective = EffectiveCounts {
        code_lines: raw.code_only_lines,
        comment_lines: raw.single_comment_only_lines + raw.multi_comment_only_lines,
        blank_lines: raw.blank_only_lines,
        mixed_lines_separate: 0,
    };

    if python_docstrings_as_comments {
        effective.comment_lines += raw.docstring_comment_lines;
    } else {
        effective.code_lines += raw.docstring_comment_lines;
    }

    let mixed_total = raw.mixed_code_single_comment_lines + raw.mixed_code_multi_comment_lines;
    match mixed_line_policy {
        MixedLinePolicy::CodeOnly => effective.code_lines += mixed_total,
        MixedLinePolicy::CodeAndComment => {
            effective.code_lines += mixed_total;
            effective.comment_lines += mixed_total;
        }
        MixedLinePolicy::CommentOnly => effective.comment_lines += mixed_total,
        MixedLinePolicy::SeparateMixedCategory => effective.mixed_lines_separate += mixed_total,
    }

    // IEEE 1045-1992 §4.2: optionally exclude preprocessor/compiler directives from code SLOC.
    // compiler_directive_lines is a subset of code_only_lines, so subtract it directly.
    if !count_compiler_directives {
        effective.code_lines = effective
            .code_lines
            .saturating_sub(raw.compiler_directive_lines);
    }

    effective
}

fn build_summary(analyzed: &[FileRecord], skipped: &[FileRecord]) -> SummaryTotals {
    let mut summary = SummaryTotals {
        files_considered: (analyzed.len() + skipped.len()) as u64,
        files_analyzed: analyzed.len() as u64,
        files_skipped: skipped.len() as u64,
        ..Default::default()
    };

    for record in analyzed {
        summary.total_physical_lines += record.raw_line_categories.total_physical_lines;
        summary.code_lines += record.effective_counts.code_lines;
        summary.comment_lines += record.effective_counts.comment_lines;
        summary.blank_lines += record.effective_counts.blank_lines;
        summary.mixed_lines_separate += record.effective_counts.mixed_lines_separate;
        summary.functions += record.raw_line_categories.functions;
        summary.classes += record.raw_line_categories.classes;
        summary.variables += record.raw_line_categories.variables;
        summary.variables_member += record.raw_line_categories.variables_member;
        summary.variables_local += record.raw_line_categories.variables_local;
        summary.variables_global += record.raw_line_categories.variables_global;
        summary.macro_definitions += record.raw_line_categories.macro_definitions;
        summary.imports += record.raw_line_categories.imports;
        summary.test_count += record.raw_line_categories.test_count;
        summary.test_assertion_count += record.raw_line_categories.test_assertion_count;
        summary.test_suite_count += record.raw_line_categories.test_suite_count;
        summary.cyclomatic_complexity +=
            u64::from(record.raw_line_categories.cyclomatic_complexity);
        if let Some(lsloc) = record.raw_line_categories.lsloc {
            *summary.lsloc.get_or_insert(0) += u64::from(lsloc);
        }
        if let Some(cov) = &record.coverage {
            summary.coverage_lines_found += u64::from(cov.lines_found);
            summary.coverage_lines_hit += u64::from(cov.lines_hit);
            summary.coverage_functions_found += u64::from(cov.functions_found);
            summary.coverage_functions_hit += u64::from(cov.functions_hit);
            summary.coverage_branches_found += u64::from(cov.branches_found);
            summary.coverage_branches_hit += u64::from(cov.branches_hit);
        }
    }

    summary
}

/// Construct a zero-filled `LanguageSummary` for the given language.
const fn zeroed_summary(language: Language) -> LanguageSummary {
    LanguageSummary {
        language,
        files: 0,
        total_physical_lines: 0,
        code_lines: 0,
        comment_lines: 0,
        blank_lines: 0,
        mixed_lines_separate: 0,
        functions: 0,
        classes: 0,
        variables: 0,
        variables_member: 0,
        variables_local: 0,
        variables_global: 0,
        macro_definitions: 0,
        imports: 0,
        test_count: 0,
        test_assertion_count: 0,
        test_suite_count: 0,
        coverage_lines_found: 0,
        coverage_lines_hit: 0,
        coverage_functions_found: 0,
        coverage_functions_hit: 0,
        coverage_branches_found: 0,
        coverage_branches_hit: 0,
        cyclomatic_complexity: 0,
        lsloc: None,
    }
}

/// Accumulate all per-file counters from `record` into an existing `LanguageSummary`.
fn accumulate_record_into_summary(entry: &mut LanguageSummary, record: &FileRecord) {
    entry.files += 1;
    let r = &record.raw_line_categories;
    entry.total_physical_lines += r.total_physical_lines;
    entry.code_lines += record.effective_counts.code_lines;
    entry.comment_lines += record.effective_counts.comment_lines;
    entry.blank_lines += record.effective_counts.blank_lines;
    entry.mixed_lines_separate += record.effective_counts.mixed_lines_separate;
    entry.functions += r.functions;
    entry.classes += r.classes;
    entry.variables += r.variables;
    entry.variables_member += r.variables_member;
    entry.variables_local += r.variables_local;
    entry.variables_global += r.variables_global;
    entry.macro_definitions += r.macro_definitions;
    entry.imports += r.imports;
    entry.test_count += r.test_count;
    entry.test_assertion_count += r.test_assertion_count;
    entry.test_suite_count += r.test_suite_count;
    entry.cyclomatic_complexity += u64::from(r.cyclomatic_complexity);
    if let Some(lsloc) = r.lsloc {
        *entry.lsloc.get_or_insert(0) += u64::from(lsloc);
    }
    if let Some(cov) = &record.coverage {
        entry.coverage_lines_found += u64::from(cov.lines_found);
        entry.coverage_lines_hit += u64::from(cov.lines_hit);
        entry.coverage_functions_found += u64::from(cov.functions_found);
        entry.coverage_functions_hit += u64::from(cov.functions_hit);
        entry.coverage_branches_found += u64::from(cov.branches_found);
        entry.coverage_branches_hit += u64::from(cov.branches_hit);
    }
}

fn build_language_summaries(analyzed: &[FileRecord]) -> Vec<LanguageSummary> {
    let mut by_language: BTreeMap<Language, LanguageSummary> = BTreeMap::new();
    for record in analyzed {
        let Some(language) = record.language else {
            continue;
        };
        let entry = by_language
            .entry(language)
            .or_insert_with(|| zeroed_summary(language));
        accumulate_record_into_summary(entry, record);
    }
    by_language.into_values().collect()
}

fn skipped_record(
    path: &Path,
    root: &Path,
    size_bytes: u64,
    status: FileStatus,
    warnings: Vec<String>,
) -> FileRecord {
    FileRecord {
        path: path_to_string(path),
        relative_path: relative_path_string(path, root),
        language: None,
        size_bytes,
        detected_encoding: None,
        raw_line_categories: RawLineCounts::default(),
        effective_counts: EffectiveCounts::default(),
        status,
        warnings,
        generated: false,
        minified: false,
        vendor: false,
        parse_mode: None,
        submodule: None,
        coverage: None,
        style_analysis: None,
        cyclomatic_complexity: None,
        lsloc: None,
        commit_count: None,
        last_commit_date: None,
        ownership: None,
        content_hash: 0,
    }
}

/// Normalize a raw lossy path string: strip any Windows verbatim / extended-length prefix,
/// then convert backslashes to forward slashes.
///
/// `std::fs::canonicalize()` on Windows returns extended-length paths that begin with
/// `\\?\` (or `\\?\UNC\` for UNC shares). Once backslashes are normalized to forward
/// slashes this would otherwise leak into report output as `//?/C:/...`, which looks
/// broken. This operates purely on the raw string, so it behaves identically on every
/// platform (the tests run on Linux too).
///
/// - `\\?\C:\foo`            -> `C:/foo`
/// - `\\?\UNC\server\share`  -> `//server/share`
/// - anything else           -> backslashes replaced with slashes, otherwise unchanged
fn normalize_path_str(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        // `\\?\UNC\server\share\...` denotes `\\server\share\...` -> `//server/share/...`
        format!("//{}", unc.replace('\\', "/"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.replace('\\', "/")
    } else {
        raw.replace('\\', "/")
    }
}

fn relative_path_string(path: &Path, root: &Path) -> String {
    normalize_path_str(&path.strip_prefix(root).unwrap_or(path).to_string_lossy())
}

fn path_to_string(path: &Path) -> String {
    normalize_path_str(&path.to_string_lossy())
}

/// Summary of the git-repository shape under a selected scan root.
///
/// Used to warn when a user points oxide-sloc at a folder that holds several
/// *independent* repositories (e.g. a `projects/` directory of separate clones),
/// which silently conflates unrelated codebases and their git metrics. A single
/// repository that contains git *submodules* is legitimate and does not count as
/// "multiple repos".
#[derive(Debug, Clone, Default)]
pub struct RepositoryLayout {
    /// The scan root this layout was computed for.
    pub root: PathBuf,
    /// `true` when the root directory is itself the top of a git repository.
    pub root_is_repo: bool,
    /// Submodule paths declared in the root's `.gitmodules`, relative to `root`.
    pub submodule_paths: Vec<PathBuf>,
    /// Independent (non-submodule) repositories found beneath `root`, relative to `root`.
    pub nested_repos: Vec<PathBuf>,
}

impl RepositoryLayout {
    /// `true` when the selection spans more than one independent repository.
    ///
    /// If the root is itself a repo, any nested non-submodule repo is a foreign
    /// checkout vendored inside it. If the root is not a repo, two or more child
    /// repos means the user picked a parent-of-repos folder.
    #[must_use]
    pub const fn has_multiple_repos(&self) -> bool {
        if self.root_is_repo {
            !self.nested_repos.is_empty()
        } else {
            self.nested_repos.len() >= 2
        }
    }
}

/// Depth (below the root) at which the nested-repo scan stops descending.
const REPO_SCAN_MAX_DEPTH: usize = 6;
/// Upper bound on directories visited by the nested-repo scan; a partial result
/// is acceptable for a best-effort caution.
const REPO_SCAN_MAX_DIRS: usize = 4000;

/// Inspect `root` for independent git repositories nested beneath it.
///
/// Performs a bounded, prune-on-first-`.git` walk: once a directory is found to
/// be a repository (or a declared submodule) the scan does not descend into it,
/// so a repo's own submodules never register as independent repos. Best-effort
/// and infallible — IO errors are swallowed and simply yield a smaller result.
#[must_use]
pub fn detect_repository_layout(root: &Path) -> RepositoryLayout {
    let mut layout = RepositoryLayout {
        root: root.to_path_buf(),
        root_is_repo: is_git_root(root),
        submodule_paths: detect_submodules(root)
            .into_iter()
            .map(|(_, path)| path)
            .collect(),
        nested_repos: Vec::new(),
    };

    // Absolute paths of declared submodules, so we can prune them from the walk.
    let submodule_dirs: HashSet<PathBuf> = layout
        .submodule_paths
        .iter()
        .map(|rel| root.join(rel))
        .collect();

    // Stack of (dir, depth) to visit; start with the root's children (depth 1).
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;

    while let Some((dir, depth)) = stack.pop() {
        if visited >= REPO_SCAN_MAX_DIRS {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            // Skip non-directories and any `.git` directory without counting them.
            if !child.is_dir() || child.file_name().and_then(|n| n.to_str()) == Some(".git") {
                continue;
            }
            visited += 1;
            match classify_child(&child, &submodule_dirs, root) {
                ChildAction::RecordRepo(rel) => layout.nested_repos.push(rel),
                ChildAction::Recurse if depth + 1 < REPO_SCAN_MAX_DEPTH => {
                    stack.push((child, depth + 1));
                }
                ChildAction::Skip | ChildAction::Recurse => {}
            }
        }
    }

    layout.nested_repos.sort();
    layout
}

/// What the nested-repo walk should do with one candidate child directory.
enum ChildAction {
    /// Prune without recording (a declared submodule — not an independent repo).
    Skip,
    /// A nested independent repository at this root-relative path; record it and do not recurse.
    RecordRepo(PathBuf),
    /// Not a repo boundary — descend into it (subject to the depth bound).
    Recurse,
}

/// Classify one child directory during the nested-repo walk. Callers have already excluded
/// non-directories and `.git` directories.
fn classify_child(child: &Path, submodule_dirs: &HashSet<PathBuf>, root: &Path) -> ChildAction {
    if submodule_dirs.contains(child) {
        ChildAction::Skip
    } else if is_git_root(child) {
        ChildAction::RecordRepo(relative_path_buf(child, root))
    } else {
        ChildAction::Recurse
    }
}

/// Path of `path` relative to `root` (falling back to `path` itself), as a `PathBuf`.
fn relative_path_buf(path: &Path, root: &Path) -> PathBuf {
    path.strip_prefix(root).unwrap_or(path).to_path_buf()
}

/// Build the human-readable warning for a multi-repository selection.
fn format_multi_repo_warning(layout: &RepositoryLayout) -> String {
    const MAX_LISTED: usize = 5;
    let total = layout.nested_repos.len();
    let listed: Vec<String> = layout
        .nested_repos
        .iter()
        .take(MAX_LISTED)
        .map(|p| path_to_string(p))
        .collect();
    let mut joined = listed.join(", ");
    if total > MAX_LISTED {
        use std::fmt::Write as _;
        let _ = write!(joined, ", … and {} more", total - MAX_LISTED);
    }
    if layout.root_is_repo {
        format!(
            "This repository contains {total} nested git {} ({joined}) that are not registered \
             submodules. Their files are being counted as part of this project; if that is not \
             intended, exclude them or scan each repository separately.",
            if total == 1 {
                "repository"
            } else {
                "repositories"
            }
        )
    } else {
        format!(
            "The selected folder contains {total} independent git repositories ({joined}). \
             oxide-sloc analyzes one repository at a time — git metrics and totals are only \
             meaningful when the root is a single repository. Select one repository as the root \
             (submodules are fine).",
        )
    }
}

/// Parse `.gitmodules` in `root` and return `(name, relative_path)` for each submodule found.
#[must_use]
pub fn detect_submodules(root: &Path) -> Vec<(String, PathBuf)> {
    let gitmodules = root.join(".gitmodules");
    if !gitmodules.is_file() {
        return Vec::new();
    }
    let Ok(content) = fs::read_to_string(&gitmodules) else {
        return Vec::new();
    };

    let mut result = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_path: Option<PathBuf> = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("[submodule \"") && trimmed.ends_with("\"]") {
            if let (Some(name), Some(path)) = (current_name.take(), current_path.take()) {
                result.push((name, path));
            }
            let name = trimmed["[submodule \"".len()..trimmed.len() - 2].to_string();
            current_name = Some(name);
        } else if let Some(rest) = trimmed.strip_prefix("path")
            && let Some(eq_pos) = rest.find('=')
        {
            let path_str = rest[eq_pos + 1..].trim();
            current_path = Some(PathBuf::from(path_str));
        }
    }
    if let (Some(name), Some(path)) = (current_name, current_path) {
        result.push((name, path));
    }

    result
}

fn build_submodule_summaries(
    analyzed: &[FileRecord],
    submodules: &[(String, PathBuf)],
    root: &Path,
) -> Vec<SubmoduleSummary> {
    // Detect each submodule's git metadata concurrently: every call spawns several git
    // subprocesses (author, date, tags, describe), and on Windows process spawn is slow — running
    // a dozen-plus submodules sequentially added seconds of dead time to the "Summarizing
    // submodules" stage. The file aggregation below is cheap and stays sequential.
    let git_infos = parallel_submodule_git(submodules, root);

    submodules
        .iter()
        .zip(git_infos)
        .map(|((name, path), git)| {
            let files: Vec<&FileRecord> = analyzed
                .iter()
                .filter(|f| f.submodule.as_deref() == Some(name.as_str()))
                .collect();

            let files_analyzed = files.len() as u64;
            let total_physical_lines = files
                .iter()
                .map(|f| f.raw_line_categories.total_physical_lines)
                .sum();
            let code_lines = files.iter().map(|f| f.effective_counts.code_lines).sum();
            let comment_lines = files.iter().map(|f| f.effective_counts.comment_lines).sum();
            let blank_lines = files.iter().map(|f| f.effective_counts.blank_lines).sum();
            let language_summaries = build_language_summaries_from_slice(&files);

            SubmoduleSummary {
                name: name.clone(),
                relative_path: path.to_string_lossy().replace('\\', "/"),
                files_analyzed,
                total_physical_lines,
                code_lines,
                comment_lines,
                blank_lines,
                language_summaries,
                git_commit_short: git.commit_short,
                git_commit_long: git.commit_long,
                git_branch: git.branch,
                git_commit_author: git.author,
                git_commit_date: git.commit_date,
                git_remote_url: git.remote_url,
            }
        })
        // Keep a detected submodule even when the active include/exclude filters
        // leave it with zero analyzed files: a real (checked-out) submodule is a
        // valid comparison scope, and dropping it here is what made the Scan
        // Delta scope controls disappear as soon as an exclude pattern was set.
        // Only phantom/uninitialized entries (no files AND no resolved git
        // metadata) are pruned.
        .filter(|s| {
            s.files_analyzed > 0 || s.git_commit_short.is_some() || s.git_commit_long.is_some()
        })
        .collect()
}

/// Run [`detect_git_for_run`] for every submodule concurrently, returning the results index-aligned
/// with `submodules`. Bounded work-stealing over a small thread pool: each item does several git
/// subprocess calls, so fanning them out cuts the sequential spawn latency. A panicked worker
/// yields `GitInfo::default()` for its items (best-effort — a missing submodule SHA is non-fatal).
fn parallel_submodule_git(submodules: &[(String, PathBuf)], root: &Path) -> Vec<GitInfo> {
    let n = submodules.len();
    if n == 0 {
        return Vec::new();
    }
    let thread_count = std::thread::available_parallelism()
        .map_or(DEFAULT_ANALYSIS_THREADS, |t| {
            t.get().min(MAX_ANALYSIS_THREADS)
        })
        .min(n);
    let next_index = AtomicUsize::new(0);

    let chunks: Vec<Vec<(usize, GitInfo)>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(thread_count);
        for _ in 0..thread_count {
            handles.push(s.spawn(|| {
                let mut local: Vec<(usize, GitInfo)> = Vec::new();
                loop {
                    let i = next_index.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    local.push((i, detect_git_for_run(&root.join(&submodules[i].1))));
                }
                local
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });

    let mut out: Vec<GitInfo> = (0..n).map(|_| GitInfo::default()).collect();
    for chunk in chunks {
        for (i, info) in chunk {
            out[i] = info;
        }
    }
    out
}

/// Dominant indent label from vote counts.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn dominant_indent_label(files: &[&StyleAnalysis]) -> String {
    let mut votes = [0u32; 6];
    for f in files {
        let idx = match f.indent_style {
            IndentStyle::Tabs => 0,
            IndentStyle::Spaces2 => 1,
            IndentStyle::Spaces4 => 2,
            IndentStyle::Spaces8 => 3,
            IndentStyle::Mixed => 4,
            IndentStyle::Unknown => 5,
        };
        votes[idx] += 1;
    }
    let labels = ["Tabs", "2-Space", "4-Space", "8-Space", "Mixed", "\u{2014}"];
    labels[votes
        .iter()
        .enumerate()
        .max_by_key(|(_, v)| *v)
        .map_or(5, |(i, _)| i)]
    .to_string()
}

/// Line-80 compliance percentage for a slice of style analyses.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn line80_pct(files: &[&StyleAnalysis]) -> u8 {
    if files.is_empty() {
        return 0;
    }
    let compliant = files
        .iter()
        .filter(|f| f.total_lines == 0 || (f.lines_over_80 as f32 / f.total_lines as f32) <= 0.05)
        .count() as u32;
    ((compliant * 100) / files.len() as u32) as u8
}

/// Column-N compliance percentage using the configured threshold (80, 100, or 120).
/// Falls back to the 80-col bucket for any threshold ≤ 80.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn line_col_pct(files: &[&StyleAnalysis], threshold: u16) -> u8 {
    if files.is_empty() {
        return 0;
    }
    let compliant = files
        .iter()
        .filter(|f| {
            let over = if threshold <= 80 {
                f.lines_over_80
            } else if threshold <= 100 {
                f.lines_over_100
            } else {
                f.lines_over_120
            };
            f.total_lines == 0 || (over as f32 / f.total_lines as f32) <= 0.05
        })
        .count() as u32;
    ((compliant * 100) / files.len() as u32) as u8
}

/// Build a `LanguageStyleGroup` from a non-empty slice of `StyleAnalysis` for one family.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn build_language_group(
    family: &str,
    files: &[&StyleAnalysis],
    col_threshold: u16,
) -> LanguageStyleGroup {
    let count = files.len() as u32;

    // Collect every unique guide name across all files in this group.
    let mut all_names: Vec<String> = Vec::new();
    for f in files {
        for g in &f.guide_scores {
            if !all_names.contains(&g.name) {
                all_names.push(g.name.clone());
            }
        }
    }

    let mut guide_avg_scores: Vec<(String, u8)> = all_names
        .into_iter()
        .map(|name| {
            let sum: u32 = files
                .iter()
                .filter_map(|f| f.guide_scores.iter().find(|g| g.name == name))
                .map(|g| u32::from(g.score_pct))
                .sum();
            let avg = (sum / count) as u8;
            (name, avg)
        })
        .collect();
    guide_avg_scores.sort_by_key(|s| std::cmp::Reverse(s.1));

    let (dominant_guide, dominant_score_pct) = guide_avg_scores
        .first()
        .map(|(n, s)| (n.clone(), *s))
        .unwrap_or_default();

    let lcp = line_col_pct(files, col_threshold);
    LanguageStyleGroup {
        language_family: family.to_string(),
        files_count: count,
        dominant_guide,
        dominant_score_pct,
        common_indent_style: dominant_indent_label(files),
        guide_avg_scores,
        line80_compliant_pct: line80_pct(files),
        line_col_compliant_pct: lcp,
    }
}

/// Build aggregate multi-language style-guide adherence.
/// Returns `None` when no files had style data.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn build_style_summary(analyzed: &[FileRecord], col_threshold: u16) -> Option<StyleSummary> {
    let all_style: Vec<&StyleAnalysis> = analyzed
        .iter()
        .filter_map(|f| f.style_analysis.as_ref())
        .collect();

    if all_style.is_empty() {
        return None;
    }

    // Group by language_family.
    let mut families: std::collections::BTreeMap<&str, Vec<&StyleAnalysis>> =
        std::collections::BTreeMap::new();
    for sa in &all_style {
        families
            .entry(sa.language_family.as_str())
            .or_default()
            .push(sa);
    }

    let mut by_language: Vec<LanguageStyleGroup> = families
        .iter()
        .map(|(family, files)| build_language_group(family, files, col_threshold))
        .collect();
    by_language.sort_by_key(|g| std::cmp::Reverse(g.files_count));

    let files_analyzed = all_style.len() as u32;
    let common_indent_style = dominant_indent_label(&all_style);
    let line80_compliant_pct = line80_pct(&all_style);
    let line_col_compliant_pct = line_col_pct(&all_style, col_threshold);

    Some(StyleSummary {
        files_analyzed,
        common_indent_style,
        line80_compliant_pct,
        line_col_compliant_pct,
        col_threshold,
        by_language,
    })
}

fn build_language_summaries_from_slice(files: &[&FileRecord]) -> Vec<LanguageSummary> {
    let mut map: BTreeMap<String, LanguageSummary> = BTreeMap::new();
    for file in files {
        let Some(lang) = file.language else { continue };
        let entry = map
            .entry(lang.display_name().to_string())
            .or_insert_with(|| zeroed_summary(lang));
        accumulate_record_into_summary(entry, file);
    }
    map.into_values().collect()
}

fn file_name_eq(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == expected)
}

fn is_excluded_dir_path(path: &Path, excluded_dirs: &[String]) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|part| excluded_dirs.iter().any(|excluded| excluded == part))
    })
}

fn is_vendor_path(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|part| matches!(part, "vendor" | "node_modules" | "packages"))
    })
}

fn is_known_lockfile(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                "Cargo.lock"
                    | "package-lock.json"
                    | "yarn.lock"
                    | "pnpm-lock.yaml"
                    | "Pipfile.lock"
                    | "poetry.lock"
                    | "composer.lock"
            )
        })
}

fn looks_generated(path: &Path, bytes: &[u8]) -> bool {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if file_name.contains(".generated.") || file_name.contains(".g.") {
        return true;
    }

    let sample = String::from_utf8_lossy(&bytes[..bytes.len().min(GENERATED_SAMPLE_BYTES)])
        .to_ascii_lowercase();
    sample.contains("@generated") || sample.contains("generated by")
}

fn looks_minified(path: &Path, bytes: &[u8]) -> bool {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if file_name.contains(".min.") {
        return true;
    }

    let sample = String::from_utf8_lossy(&bytes[..bytes.len().min(MINIFIED_SAMPLE_BYTES)]);
    let longest_line = sample.lines().map(str::len).max().unwrap_or(0);
    let whitespace = sample.chars().filter(|c| c.is_whitespace()).count();
    longest_line > MINIFIED_LINE_THRESHOLD && whitespace * 100 < sample.len().max(1)
}

fn is_binary(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF])
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
    {
        return false;
    }

    let sample = &bytes[..bytes.len().min(BINARY_SAMPLE_BYTES)];
    sample.contains(&0)
}

/// Decode a BOM-stripped UTF-16 byte slice using the given encoding.
/// Returns `(text, encoding_label, warnings)`.
fn decode_utf16_bom(
    bom_stripped: &[u8],
    encoding: &'static encoding_rs::Encoding,
    label: &str,
) -> (String, String, Vec<String>) {
    let (cow, _, had_errors) = encoding.decode(bom_stripped);
    let mut warnings = Vec::new();
    if had_errors {
        warnings.push(format!("{label} decode contained replacement characters"));
    }
    (cow.into_owned(), label.into(), warnings)
}

fn decode_bytes(bytes: &[u8]) -> std::result::Result<(String, String, Vec<String>), String> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let text = String::from_utf8(bytes[3..].to_vec()).map_err(|err| err.to_string())?;
        return Ok((text, "utf-8-bom".into(), vec![]));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return Ok(decode_utf16_bom(&bytes[2..], UTF_16LE, "utf-16le"));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return Ok(decode_utf16_bom(&bytes[2..], UTF_16BE, "utf-16be"));
    }

    // Multiple statements in the else branch make map_or_else awkward here.
    #[allow(clippy::option_if_let_else)]
    if let Ok(text) = String::from_utf8(bytes.to_vec()) {
        Ok((text, "utf-8".into(), vec![]))
    } else {
        let (cow, _, had_errors) = WINDOWS_1252.decode(bytes);
        let mut warnings = vec!["decoded using windows-1252 fallback".into()];
        if had_errors {
            warnings.push("fallback decode contained replacement characters".into());
        }
        Ok((cow.into_owned(), "windows-1252".into(), warnings))
    }
}

fn compile_globset(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }

    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder
            .add(Glob::new(pattern).with_context(|| format!("invalid glob pattern: {pattern}"))?);
    }
    Ok(Some(
        builder.build().context("failed to compile glob filters")?,
    ))
}

fn parse_enabled_languages(enabled: &[String]) -> Result<Option<BTreeSet<Language>>> {
    if enabled.is_empty() {
        return Ok(None);
    }

    let supported = supported_languages();
    let mut set = BTreeSet::new();
    for name in enabled {
        let language = Language::from_name(name)
            .with_context(|| format!("unsupported language in config: {name}"))?;
        if !supported.contains(&language) {
            anyhow::bail!("language {name} is not supported in this build");
        }
        set.insert(language);
    }
    Ok(Some(set))
}

/// # Errors
///
/// Returns an error if serialization fails or the output file cannot be written.
pub fn write_json(run: &AnalysisRun, output_path: &Path) -> Result<()> {
    let json = serde_json::to_string_pretty(run).context("failed to serialize analysis run")?;
    fs::write(output_path, json)
        .with_context(|| format!("failed to write JSON output to {}", output_path.display()))
}

/// # Errors
///
/// Returns an error if the file cannot be read or the JSON cannot be parsed.
pub fn read_json(path: &Path) -> Result<AnalysisRun> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("failed to read result file {}", path.display()))?;
    serde_json::from_str(&contents)
        .with_context(|| format!("failed to parse JSON result {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_str_strips_verbatim_drive_prefix() {
        assert_eq!(
            normalize_path_str(r"\\?\C:\jenkins-agent\repo\CMakeLists.txt"),
            "C:/jenkins-agent/repo/CMakeLists.txt"
        );
    }

    #[test]
    fn normalize_path_str_strips_verbatim_unc_prefix() {
        assert_eq!(
            normalize_path_str(r"\\?\UNC\server\share\proj\main.rs"),
            "//server/share/proj/main.rs"
        );
    }

    #[test]
    fn normalize_path_str_leaves_plain_paths_unchanged() {
        // Relative path with backslashes -> only slash normalization applies.
        assert_eq!(normalize_path_str(r"src\foo\bar.rs"), "src/foo/bar.rs");
        // Already-forward-slash path is untouched.
        assert_eq!(normalize_path_str("src/foo/bar.rs"), "src/foo/bar.rs");
        // Plain absolute drive path (no verbatim prefix) is untouched except slashes.
        assert_eq!(normalize_path_str(r"C:\foo\bar.rs"), "C:/foo/bar.rs");
    }

    #[test]
    fn effective_counts_respect_code_only_policy() {
        let raw = RawLineCounts {
            code_only_lines: 2,
            single_comment_only_lines: 1,
            mixed_code_single_comment_lines: 3,
            docstring_comment_lines: 2,
            ..RawLineCounts::default()
        };
        let counts = compute_effective_counts(&raw, MixedLinePolicy::CodeOnly, true, true);
        assert_eq!(counts.code_lines, 5);
        assert_eq!(counts.comment_lines, 3);
    }

    #[test]
    fn effective_counts_can_separate_mixed() {
        let raw = RawLineCounts {
            mixed_code_single_comment_lines: 2,
            mixed_code_multi_comment_lines: 1,
            ..RawLineCounts::default()
        };
        let counts =
            compute_effective_counts(&raw, MixedLinePolicy::SeparateMixedCategory, true, true);
        assert_eq!(counts.mixed_lines_separate, 3);
        assert_eq!(counts.code_lines, 0);
        assert_eq!(counts.comment_lines, 0);
    }

    #[test]
    fn windows_1252_fallback_decodes() {
        let bytes = vec![0x48, 0x65, 0x6c, 0x6c, 0x6f, 0x96, 0x57];
        let (text, encoding, warnings) = decode_bytes(&bytes).unwrap();
        assert_eq!(encoding, "windows-1252");
        // 0x96 in windows-1252 decodes to U+2013; assert via escape to keep the source ASCII.
        assert!(text.contains('\u{2013}'));
        assert!(!warnings.is_empty());
    }

    // ── Pure predicate tests ─────────────────────────────────────────────────

    #[test]
    fn is_binary_detects_null_byte() {
        let bytes = b"hello\x00world";
        assert!(is_binary(bytes));
    }

    #[test]
    fn is_binary_clean_text_is_not_binary() {
        let bytes = b"fn main() { println!(\"hello\"); }";
        assert!(!is_binary(bytes));
    }

    #[test]
    fn is_binary_utf8_bom_not_binary() {
        let bytes = b"\xef\xbb\xbffn main() {}";
        assert!(!is_binary(bytes));
    }

    #[test]
    fn looks_generated_at_generated_marker() {
        let bytes = b"// @generated by protoc-gen-rust\nfn foo() {}";
        assert!(looks_generated(Path::new("foo.rs"), bytes));
    }

    #[test]
    fn looks_generated_do_not_edit_marker() {
        // "Code generated by" triggers detection (contains the "generated by" substring).
        let bytes = b"// Code generated by build.rs. DO NOT EDIT.\nuse foo;";
        assert!(looks_generated(Path::new("foo.rs"), bytes));
        // @generated also triggers detection independently.
        let bytes2 = b"// @generated\nuse foo;";
        assert!(looks_generated(Path::new("foo.rs"), bytes2));
    }

    #[test]
    fn looks_generated_normal_file_not_generated() {
        let bytes = b"fn main() {\n    println!(\"hello\");\n}\n";
        assert!(!looks_generated(Path::new("main.rs"), bytes));
    }

    #[test]
    fn looks_minified_dot_min_filename() {
        let bytes = b"function a(){return 1}";
        assert!(looks_minified(Path::new("bundle.min.js"), bytes));
    }

    #[test]
    fn looks_minified_normal_file_not_minified() {
        let bytes = b"function hello() {\n    return 1;\n}\n";
        assert!(!looks_minified(Path::new("app.js"), bytes));
    }

    #[test]
    fn looks_minified_very_long_line() {
        let long_line: Vec<u8> = b"x".repeat(MINIFIED_LINE_THRESHOLD + 1);
        assert!(looks_minified(Path::new("app.js"), &long_line));
    }

    #[test]
    fn is_known_lockfile_cargo_lock() {
        assert!(is_known_lockfile(Path::new("Cargo.lock")));
    }

    #[test]
    fn is_known_lockfile_package_lock_json() {
        assert!(is_known_lockfile(Path::new("package-lock.json")));
    }

    #[test]
    fn is_known_lockfile_yarn_lock() {
        assert!(is_known_lockfile(Path::new("yarn.lock")));
    }

    #[test]
    fn is_known_lockfile_normal_file_is_not_lockfile() {
        assert!(!is_known_lockfile(Path::new("src/lib.rs")));
    }

    #[test]
    fn is_vendor_path_node_modules() {
        assert!(is_vendor_path(Path::new("node_modules/react/index.js")));
    }

    #[test]
    fn is_vendor_path_vendor_dir() {
        assert!(is_vendor_path(Path::new("vendor/anyhow/src/lib.rs")));
    }

    #[test]
    fn is_vendor_path_normal_src_is_not_vendor() {
        assert!(!is_vendor_path(Path::new("src/lib.rs")));
    }

    #[test]
    fn is_excluded_dir_path_matches_excluded() {
        let excluded = vec![".git".into(), "target".into()];
        assert!(is_excluded_dir_path(Path::new(".git/config"), &excluded));
    }

    #[test]
    fn is_excluded_dir_path_non_excluded_is_ok() {
        let excluded = vec![".git".into(), "target".into()];
        assert!(!is_excluded_dir_path(Path::new("src/main.rs"), &excluded));
    }

    #[test]
    fn decode_bytes_utf8_bom_stripped() {
        let bytes = b"\xef\xbb\xbffn main() {}";
        let (text, encoding, _) = decode_bytes(bytes).unwrap();
        // BOM is detected — encoding label includes "bom" indicator
        assert!(
            encoding.contains("utf-8"),
            "should be utf-8 variant, got {encoding}"
        );
        assert!(text.starts_with("fn"));
    }

    #[test]
    fn decode_bytes_plain_utf8() {
        let bytes = b"hello world";
        let (text, encoding, warnings) = decode_bytes(bytes).unwrap();
        assert_eq!(encoding, "utf-8");
        assert_eq!(text, "hello world");
        assert!(warnings.is_empty());
    }

    // ── UTF-16 BOM decoding ──────────────────────────────────────────────────

    #[test]
    fn decode_bytes_utf16le_bom() {
        // Encode "hi" as UTF-16 LE with BOM: FF FE 68 00 69 00
        let mut bytes = vec![0xFF, 0xFE];
        for ch in "hi\n".encode_utf16() {
            bytes.extend_from_slice(&ch.to_le_bytes());
        }
        let (text, encoding, _warnings) = decode_bytes(&bytes).unwrap();
        assert_eq!(encoding, "utf-16le");
        assert!(text.contains('h') && text.contains('i'));
    }

    #[test]
    fn decode_bytes_utf16be_bom() {
        // Encode "ok" as UTF-16 BE with BOM: FE FF 00 6F 00 6B
        let mut bytes = vec![0xFE, 0xFF];
        for ch in "ok\n".encode_utf16() {
            bytes.extend_from_slice(&ch.to_be_bytes());
        }
        let (text, encoding, _warnings) = decode_bytes(&bytes).unwrap();
        assert_eq!(encoding, "utf-16be");
        assert!(text.contains('o') && text.contains('k'));
    }

    #[test]
    fn is_binary_utf16le_bom_not_binary() {
        // UTF-16 LE BOM followed by null bytes — should NOT be binary
        let bytes = &[0xFF, 0xFE, 0x68, 0x00];
        assert!(!is_binary(bytes));
    }

    #[test]
    fn is_binary_utf16be_bom_not_binary() {
        let bytes = &[0xFE, 0xFF, 0x00, 0x68];
        assert!(!is_binary(bytes));
    }

    // ── MixedLinePolicy branches ─────────────────────────────────────────────

    #[test]
    fn effective_counts_code_and_comment_policy() {
        let raw = RawLineCounts {
            mixed_code_single_comment_lines: 3,
            mixed_code_multi_comment_lines: 2,
            ..RawLineCounts::default()
        };
        let counts = compute_effective_counts(&raw, MixedLinePolicy::CodeAndComment, true, true);
        // Both code and comment incremented by mixed_total (5)
        assert_eq!(counts.code_lines, 5);
        assert_eq!(counts.comment_lines, 5);
        assert_eq!(counts.mixed_lines_separate, 0);
    }

    #[test]
    fn effective_counts_comment_only_policy() {
        let raw = RawLineCounts {
            mixed_code_single_comment_lines: 4,
            mixed_code_multi_comment_lines: 1,
            ..RawLineCounts::default()
        };
        let counts = compute_effective_counts(&raw, MixedLinePolicy::CommentOnly, true, true);
        assert_eq!(counts.code_lines, 0);
        assert_eq!(counts.comment_lines, 5);
        assert_eq!(counts.mixed_lines_separate, 0);
    }

    #[test]
    fn effective_counts_docstrings_as_code_when_flag_false() {
        let raw = RawLineCounts {
            code_only_lines: 10,
            docstring_comment_lines: 3,
            ..RawLineCounts::default()
        };
        // python_docstrings_as_comments = false → docstrings counted as code
        let counts = compute_effective_counts(&raw, MixedLinePolicy::CodeOnly, false, true);
        assert_eq!(counts.code_lines, 13);
        assert_eq!(counts.comment_lines, 0);
    }

    #[test]
    fn effective_counts_exclude_compiler_directives() {
        let raw = RawLineCounts {
            code_only_lines: 10,
            compiler_directive_lines: 3,
            ..RawLineCounts::default()
        };
        // count_compiler_directives = false → subtract directive lines from code
        let counts = compute_effective_counts(&raw, MixedLinePolicy::CodeOnly, true, false);
        assert_eq!(counts.code_lines, 7);
    }

    #[test]
    fn effective_counts_directives_not_subtracted_below_zero() {
        let raw = RawLineCounts {
            code_only_lines: 2,
            compiler_directive_lines: 5, // more than code — saturating_sub
            ..RawLineCounts::default()
        };
        let counts = compute_effective_counts(&raw, MixedLinePolicy::CodeOnly, true, false);
        assert_eq!(counts.code_lines, 0); // saturated at 0
    }

    // ── COCOMO modes ─────────────────────────────────────────────────────────

    #[test]
    fn cocomo_organic_computes_positive_values() {
        let est = compute_cocomo(5_000, CocomoMode::Organic);
        assert!(est.ksloc > 0.0);
        assert!(est.effort_person_months > 0.0);
        assert!(est.duration_months > 0.0);
        assert!(est.avg_staff > 0.0);
        assert_eq!(est.mode, CocomoMode::Organic);
    }

    #[test]
    fn cocomo_semi_detached_computes_positive_values() {
        let est = compute_cocomo(20_000, CocomoMode::SemiDetached);
        assert!(est.ksloc > 0.0);
        assert!(est.effort_person_months > 0.0);
        assert!(est.duration_months > 0.0);
        assert_eq!(est.mode, CocomoMode::SemiDetached);
    }

    #[test]
    fn cocomo_embedded_computes_positive_values() {
        let est = compute_cocomo(100_000, CocomoMode::Embedded);
        assert!(est.effort_person_months > 0.0);
        assert_eq!(est.mode, CocomoMode::Embedded);
    }

    #[test]
    fn cocomo_zero_lines_produces_zero_effort() {
        let est = compute_cocomo(0, CocomoMode::Organic);
        assert!((est.ksloc).abs() < f64::EPSILON);
        // Zero KSLOC → effort = 2.4 * 0^1.05 = 0
        assert!((est.effort_person_months - 0.0).abs() < 0.01);
    }

    // ── parse_activity_log (git hotspots) ─────────────────────────────────────

    #[test]
    fn parse_activity_log_counts_and_dates_per_file() {
        let out = "\u{0}2024-03-02T10:00:00+00:00\n\
                   M\tsrc/a.rs\n\
                   A\tsrc/b.rs\n\
                   \u{0}2024-03-01T09:00:00+00:00\n\
                   M\tsrc/a.rs\n";
        let map = parse_activity_log(out);
        assert_eq!(map["src/a.rs"].0, 2, "a.rs touched in two commits");
        assert_eq!(map["src/b.rs"].0, 1, "b.rs touched once");
        // Newest-first: a.rs keeps the most recent date.
        assert_eq!(
            map["src/a.rs"].1.as_deref(),
            Some("2024-03-02T10:00:00+00:00")
        );
    }

    #[test]
    fn parse_activity_log_attributes_rename_to_new_path() {
        let out = "\u{0}2024-03-02T10:00:00+00:00\nR100\tsrc/old.rs\tsrc/new.rs\n";
        let map = parse_activity_log(out);
        assert_eq!(map["src/new.rs"].0, 1);
        assert!(!map.contains_key("src/old.rs"));
    }

    #[test]
    fn parse_activity_log_empty_is_empty() {
        assert!(parse_activity_log("").is_empty());
    }

    // ── Branch-prefix work categories ─────────────────────────────────────────
    #[test]
    fn classify_branch_prefix_maps_synonyms() {
        assert_eq!(classify_branch_prefix("feature/login"), "feature");
        assert_eq!(classify_branch_prefix("feat/login"), "feature");
        assert_eq!(classify_branch_prefix("fix/crash"), "fix");
        assert_eq!(classify_branch_prefix("bugfix/crash"), "fix");
        assert_eq!(classify_branch_prefix("hotfix/urgent"), "hotfix");
        assert_eq!(classify_branch_prefix("release/1.2.0"), "release");
        assert_eq!(classify_branch_prefix("chore/deps"), "chore");
        assert_eq!(classify_branch_prefix("build/ci"), "chore");
        assert_eq!(classify_branch_prefix("docs/readme"), "docs");
        assert_eq!(classify_branch_prefix("refactor/core"), "refactor");
        // Case-insensitive on the prefix.
        assert_eq!(classify_branch_prefix("Feature/Login"), "feature");
        // Unknown prefixes and bare names fall into `other`.
        assert_eq!(classify_branch_prefix("dev"), "other");
        assert_eq!(classify_branch_prefix("wip/experiment"), "other");
        assert_eq!(classify_branch_prefix(""), "other");
    }

    #[test]
    fn extract_merge_branch_handles_common_subjects() {
        assert_eq!(
            extract_merge_branch("Merge branch 'feature/login'").as_deref(),
            Some("feature/login")
        );
        assert_eq!(
            extract_merge_branch("Merge branch 'feature/login' into develop").as_deref(),
            Some("feature/login")
        );
        assert_eq!(
            extract_merge_branch("Merge remote-tracking branch 'origin/hotfix/x'").as_deref(),
            Some("hotfix/x")
        );
        assert_eq!(
            extract_merge_branch("Merge pull request #42 from someone/fix/null-deref").as_deref(),
            Some("fix/null-deref")
        );
        // A subject with no recoverable branch token yields None (e.g. squash/octopus).
        assert_eq!(
            extract_merge_branch("Squashed commit of the whole PR"),
            None
        );
    }

    #[test]
    fn parse_merge_log_tallies_categories() {
        let out = "a1b2c3d\u{1f}2024-05-02T10:00:00+00:00\u{1f}Merge branch 'feature/a'\n\
                   b2c3d4e\u{1f}2024-05-01T10:00:00+00:00\u{1f}Merge branch 'feature/b' into main\n\
                   c3d4e5f\u{1f}2024-04-30T10:00:00+00:00\u{1f}Merge pull request #7 from u/hotfix/c\n\
                   d4e5f6a\u{1f}2024-04-29T10:00:00+00:00\u{1f}Squashed commit, no branch\n";
        let merges = parse_merge_log(out);
        // The squash line carries no branch and is dropped.
        assert_eq!(merges.len(), 3);
        let cats = tally_branch_categories(&merges);
        let feature = cats.iter().find(|c| c.category == "feature").unwrap();
        assert_eq!(feature.count, 2);
        let hotfix = cats.iter().find(|c| c.category == "hotfix").unwrap();
        assert_eq!(hotfix.count, 1);
        // Ordered by count descending — feature (2) precedes hotfix (1).
        assert_eq!(cats.first().unwrap().category, "feature");
    }

    #[test]
    fn dominant_branch_category_prefers_named_over_other() {
        let cats = vec![
            BranchCategoryCount {
                category: "other".into(),
                count: 9,
            },
            BranchCategoryCount {
                category: "fix".into(),
                count: 2,
            },
        ];
        // Even though `other` has the higher count, a named category wins.
        assert_eq!(dominant_branch_category(&cats).as_deref(), Some("fix"));
        // With only `other`, it falls back to `other`.
        let only_other = vec![BranchCategoryCount {
            category: "other".into(),
            count: 3,
        }];
        assert_eq!(
            dominant_branch_category(&only_other).as_deref(),
            Some("other")
        );
        assert_eq!(dominant_branch_category(&[]), None);
    }

    // ── Attribution cost estimate ─────────────────────────────────────────────
    #[test]
    fn attribution_severity_buckets_by_file_count() {
        assert_eq!(
            classify_attribution_severity(0, 0),
            AttributionSeverity::Light
        );
        assert_eq!(
            classify_attribution_severity(1_999, 0),
            AttributionSeverity::Light
        );
        assert_eq!(
            classify_attribution_severity(2_000, 0),
            AttributionSeverity::Moderate
        );
        assert_eq!(
            classify_attribution_severity(9_999, 0),
            AttributionSeverity::Moderate
        );
        assert_eq!(
            classify_attribution_severity(10_000, 0),
            AttributionSeverity::Heavy
        );
    }

    #[test]
    fn attribution_severity_promoted_by_deep_history() {
        // A moderate file count over a huge history is promoted to heavy.
        assert_eq!(
            classify_attribution_severity(3_000, 60_000),
            AttributionSeverity::Heavy
        );
        // A small-but-not-tiny repo with deep history becomes moderate.
        assert_eq!(
            classify_attribution_severity(1_500, 60_000),
            AttributionSeverity::Moderate
        );
        // A truly tiny repo stays light even with deep history.
        assert_eq!(
            classify_attribution_severity(100, 60_000),
            AttributionSeverity::Light
        );
        // Deep history never downgrades an already-heavy repo.
        assert_eq!(
            classify_attribution_severity(20_000, 60_000),
            AttributionSeverity::Heavy
        );
    }

    #[test]
    fn attribution_estimate_holds_invariants() {
        // Exercises the full estimate body against a real path. Assertions are limited to
        // invariants that hold whether or not `.git` is present in the test environment, so the
        // test is robust in CI, offline tarball builds, and local dev alike.
        let est = estimate_attribution_cost(std::path::Path::new(env!("CARGO_MANIFEST_DIR")));
        assert_eq!(
            est.recommend_attribution,
            est.severity != AttributionSeverity::Heavy
        );
        assert_eq!(est.estimated_seconds, est.blameable_files.div_ceil(50));
        if !est.is_git {
            assert_eq!(est.blameable_files, 0);
            assert_eq!(est.commit_count, 0);
        }
    }

    // ── Code-ownership attribution ────────────────────────────────────────────

    #[test]
    fn parse_blame_porcelain_extracts_one_identity_per_line() {
        let out = "\
abc123 1 1 2
author Nima Shafie
author-mail <nimzshafie@gmail.com>
author-time 1700000000
summary first
filename src/a.rs
\tfirst line of code
abc123 2 2
author Nima Shafie
author-mail <nimzshafie@gmail.com>
\tsecond line
def456 3 3
author Other Dev
author-mail <other@example.com>
\tthird line
";
        let ids = parse_blame_porcelain(out);
        assert_eq!(ids.len(), 3, "one identity per TAB-prefixed content line");
        assert_eq!(ids[0].name, "Nima Shafie");
        assert_eq!(ids[0].email, "nimzshafie@gmail.com");
        assert_eq!(ids[2].name, "Other Dev");
        assert_eq!(ids[2].email, "other@example.com");
    }

    #[test]
    fn parse_blame_porcelain_empty_is_empty() {
        assert!(parse_blame_porcelain("").is_empty());
    }

    #[test]
    fn normalize_email_key_merges_case_and_plus_tag() {
        let a = RawIdentity {
            name: "Nima Shafie".into(),
            email: "Nima@Example.COM".into(),
        };
        let b = RawIdentity {
            name: "nshafie".into(),
            email: "nima+work@example.com".into(),
        };
        assert_eq!(normalize_email_key(&a), normalize_email_key(&b));
    }

    #[test]
    fn normalize_email_key_distinct_emails_do_not_merge() {
        let a = RawIdentity {
            name: "Nima Shafie".into(),
            email: "nima@corp.example".into(),
        };
        let b = RawIdentity {
            name: "Nima Shafie".into(),
            email: "nima@personal.example".into(),
        };
        // Cross-email merges are a later interactive step, not an auto-merge.
        assert_ne!(normalize_email_key(&a), normalize_email_key(&b));
    }

    #[test]
    fn normalize_email_key_missing_email_falls_back_to_name() {
        let a = RawIdentity {
            name: "Anon Dev".into(),
            email: String::new(),
        };
        let b = RawIdentity {
            name: "anon dev".into(),
            email: "not.committed.yet".into(),
        };
        assert_eq!(normalize_email_key(&a), "name:anon dev");
        assert_eq!(normalize_email_key(&a), normalize_email_key(&b));
    }

    #[test]
    fn author_resolver_folds_same_email_and_orders_by_code() {
        let mut r = AuthorResolver::default();
        let id_a1 = r.resolve(&RawIdentity {
            name: "Nima Shafie".into(),
            email: "nima@example.com".into(),
        });
        let id_a2 = r.resolve(&RawIdentity {
            name: "nshafie".into(),
            email: "NIMA@example.com".into(),
        });
        let id_b = r.resolve(&RawIdentity {
            name: "Other".into(),
            email: "other@example.com".into(),
        });
        assert_eq!(id_a1, id_a2, "same email folds into one author");
        assert_ne!(id_a1, id_b);

        // Give author B more code so it should sort first after finish().
        r.authors[id_a1 as usize].counts.code_lines = 10;
        r.authors[id_b as usize].counts.code_lines = 50;
        let mut records: Vec<FileRecord> = Vec::new();
        let authors = r.finish(&mut records);
        assert_eq!(authors.len(), 2);
        assert_eq!(authors[0].canonical_email, "other@example.com");
        assert_eq!(authors[0].id, 0);
        assert_eq!(authors[1].aliases.len(), 2, "two spellings recorded");
    }

    // ── Post-hoc identity merging ─────────────────────────────────────────────

    fn author(id: u32, name: &str, email: &str, code: u64) -> Author {
        Author {
            id,
            canonical_name: name.into(),
            canonical_email: email.into(),
            aliases: vec![RawIdentity {
                name: name.into(),
                email: email.into(),
            }],
            counts: AuthorLineCounts {
                code_lines: code,
                comment_lines: 0,
                blank_lines: 0,
                total_lines: code,
            },
            commit_count: 0,
        }
    }

    /// A minimal `AnalysisRun` carrying the given authors and one empty-ownership file record.
    fn minimal_run_with_authors(authors: Vec<Author>) -> AnalysisRun {
        AnalysisRun {
            tool: ToolMetadata {
                name: "sloc".into(),
                version: "0.0.1".into(),
                run_id: "merge-test".into(),
                timestamp_utc: Utc::now(),
            },
            environment: EnvironmentMetadata {
                operating_system: "test".into(),
                architecture: "x86_64".into(),
                runtime_mode: "test".into(),
                initiator_username: "tester".into(),
                initiator_hostname: "testhost".into(),
                ci_name: None,
            },
            effective_configuration: AppConfig::default(),
            input_roots: vec!["/tmp/test".into()],
            summary_totals: SummaryTotals::default(),
            totals_by_language: vec![],
            per_file_records: vec![FileRecord {
                path: "a.rs".into(),
                relative_path: "a.rs".into(),
                language: Some(Language::Rust),
                size_bytes: 50,
                detected_encoding: Some("utf-8".into()),
                raw_line_categories: RawLineCounts::default(),
                effective_counts: EffectiveCounts::default(),
                status: FileStatus::AnalyzedExact,
                warnings: vec![],
                generated: false,
                minified: false,
                vendor: false,
                parse_mode: Some(ParseMode::Lexical),
                submodule: None,
                coverage: None,
                style_analysis: None,
                cyclomatic_complexity: None,
                lsloc: None,
                commit_count: None,
                last_commit_date: None,
                ownership: None,
                content_hash: 0,
            }],
            skipped_file_records: vec![],
            warnings: vec![],
            submodule_summaries: vec![],
            git_commit_short: None,
            git_branch: None,
            git_commit_long: None,
            git_commit_author: None,
            git_tags: None,
            git_nearest_tag: None,
            git_commit_date: None,
            git_remote_url: None,
            style_summary: None,
            cocomo: None,
            uloc: 0,
            dryness_pct: None,
            duplicate_groups: vec![],
            duplicates_excluded: 0,
            authors,
            coverage_diagnostics: None,
            branch_activity: None,
        }
    }

    #[test]
    fn identity_map_merge_and_unmerge() {
        let mut map = IdentityMap::default();
        map.merge(
            &["nima@corp.com".into(), "nima@personal.com".into()],
            Some("Nima Shafie"),
        );
        assert_eq!(map.groups.len(), 1);
        assert!(map.group_for("NIMA@CORP.COM").is_some(), "case-insensitive");
        // Merging an overlapping selection extends the same group rather than duplicating.
        map.merge(
            &["nima@corp.com".into(), "nima@laptop.com".into()],
            Some("Nima Shafie"),
        );
        assert_eq!(map.groups.len(), 1);
        assert_eq!(map.groups[0].members.len(), 3);
        let canonical = map.groups[0].canonical_email.clone();
        map.unmerge(&canonical);
        assert!(map.groups.is_empty());
    }

    #[test]
    fn identity_map_to_mailmap_lists_aliases() {
        let mut map = IdentityMap::default();
        map.merge(&["a@x.com".into(), "b@y.com".into()], Some("Real Name"));
        let mm = map.to_mailmap();
        // Canonical (a@x.com, the sorted-first) is not emitted as its own alias line.
        assert!(mm.contains("Real Name <a@x.com> <b@y.com>"));
        assert_eq!(mm.matches("Real Name <").count(), 1);
    }

    #[test]
    fn apply_identity_map_folds_authors_and_ownership() {
        let mut run = minimal_run_with_authors(vec![
            author(0, "Nima Shafie", "nima@corp.com", 100),
            author(1, "nshafie", "nima@personal.com", 40),
            author(2, "Other", "other@x.com", 30),
        ]);
        // One file owned across the two soon-to-merge identities.
        run.per_file_records[0].ownership = Some(vec![
            FileOwnership {
                author_id: 0,
                counts: AuthorLineCounts {
                    code_lines: 100,
                    comment_lines: 0,
                    blank_lines: 0,
                    total_lines: 100,
                },
            },
            FileOwnership {
                author_id: 1,
                counts: AuthorLineCounts {
                    code_lines: 40,
                    comment_lines: 0,
                    blank_lines: 0,
                    total_lines: 40,
                },
            },
        ]);

        let mut map = IdentityMap::default();
        map.merge(
            &["nima@corp.com".into(), "nima@personal.com".into()],
            Some("Nima Shafie"),
        );
        apply_identity_map(&mut run, &map);

        assert_eq!(run.authors.len(), 2, "two identities folded into one");
        let nima = run
            .authors
            .iter()
            .find(|a| a.canonical_name == "Nima Shafie")
            .expect("merged author present");
        assert_eq!(nima.counts.code_lines, 140, "counts summed");
        assert_eq!(nima.aliases.len(), 2, "both aliases retained");
        assert_eq!(run.authors[0].canonical_name, "Nima Shafie", "sorts first");
        // The file's two ownership rows for the merged pair collapse into one.
        let own = run.per_file_records[0].ownership.as_ref().unwrap();
        let nima_own = own
            .iter()
            .find(|o| o.author_id == run.authors[0].id)
            .unwrap();
        assert_eq!(nima_own.counts.code_lines, 140);
    }

    #[test]
    fn auto_merge_folds_github_noreply_into_real_email() {
        let mut run = minimal_run_with_authors(vec![
            author(0, "Nima Shafie", "nima@gmail.com", 200),
            author(
                1,
                "Nima Shafie",
                "69773301+NimaShafie@users.noreply.github.com",
                30,
            ),
            author(
                2,
                "copilot-swe-agent[bot]",
                "1+Copilot@users.noreply.github.com",
                10,
            ),
        ]);
        run.per_file_records[0].ownership = Some(vec![
            FileOwnership {
                author_id: 0,
                counts: AuthorLineCounts {
                    code_lines: 200,
                    comment_lines: 0,
                    blank_lines: 0,
                    total_lines: 200,
                },
            },
            FileOwnership {
                author_id: 1,
                counts: AuthorLineCounts {
                    code_lines: 30,
                    comment_lines: 0,
                    blank_lines: 0,
                    total_lines: 30,
                },
            },
        ]);

        auto_merge_noreply_identities(&mut run);

        // The two "Nima Shafie" rows collapse; the unrelated bot no-reply stays separate.
        assert_eq!(
            run.authors.len(),
            2,
            "noreply Nima folded into real-email Nima"
        );
        let nima = run
            .authors
            .iter()
            .find(|a| a.canonical_name == "Nima Shafie")
            .expect("merged author present");
        assert_eq!(
            nima.canonical_email, "nima@gmail.com",
            "real email preferred"
        );
        assert_eq!(nima.counts.code_lines, 230, "counts summed");
        assert!(
            run.authors
                .iter()
                .any(|a| a.canonical_name == "copilot-swe-agent[bot]"),
            "bot identity not merged into a same-named person",
        );
        // The file's two ownership rows for the merged pair collapse into one.
        let own = run.per_file_records[0].ownership.as_ref().unwrap();
        let nima_own = own.iter().find(|o| o.author_id == nima.id).unwrap();
        assert_eq!(nima_own.counts.code_lines, 230);
    }

    // ── Path / git helpers ────────────────────────────────────────────────────

    #[test]
    fn parse_url_line_extracts_url() {
        assert_eq!(
            parse_url_line("url = https://example.com/repo.git"),
            Some("https://example.com/repo.git")
        );
    }

    #[test]
    fn parse_url_line_returns_none_for_non_url_key() {
        assert_eq!(
            parse_url_line("fetch = +refs/heads/*:refs/remotes/origin/*"),
            None
        );
    }

    #[test]
    fn parse_url_line_returns_none_for_empty_url() {
        assert_eq!(parse_url_line("url = "), None);
    }

    #[test]
    fn looks_generated_generated_filename_extension() {
        // Files with ".generated." in name are detected without reading bytes
        let bytes = b"// normal code\n";
        assert!(looks_generated(Path::new("schema.generated.ts"), bytes));
    }

    #[test]
    fn looks_generated_dot_g_extension() {
        let bytes = b"// normal code\n";
        assert!(looks_generated(Path::new("parser.g.cs"), bytes));
    }

    #[test]
    fn looks_minified_whitespace_ratio_is_ok() {
        // Low whitespace ratio but NOT over the line length threshold → not minified
        let normal = b"var x=1,y=2,z=3;\n";
        assert!(!looks_minified(Path::new("app.js"), normal));
    }

    #[test]
    fn is_known_lockfile_pnpm() {
        assert!(is_known_lockfile(Path::new("pnpm-lock.yaml")));
    }

    #[test]
    fn is_known_lockfile_pipfile() {
        assert!(is_known_lockfile(Path::new("Pipfile.lock")));
    }

    #[test]
    fn is_known_lockfile_poetry() {
        assert!(is_known_lockfile(Path::new("poetry.lock")));
    }

    #[test]
    fn is_known_lockfile_composer() {
        assert!(is_known_lockfile(Path::new("composer.lock")));
    }

    // ── resolve_scan_targets ──────────────────────────────────────────────────

    #[test]
    fn resolve_scan_targets_empty_returns_root() {
        let root = Path::new("/tmp/project");
        let mut warnings = Vec::new();
        let targets = resolve_scan_targets(root, &[], &mut warnings);
        assert_eq!(targets, vec![root.to_path_buf()]);
        assert!(warnings.is_empty());
    }

    #[test]
    fn resolve_scan_targets_keeps_existing_subdirs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::create_dir_all(root.join("crates/foo")).expect("mkdir crates/foo");

        let mut warnings = Vec::new();
        let subs = vec!["src".to_string(), "crates/foo".to_string()];
        let targets = resolve_scan_targets(root, &subs, &mut warnings);

        assert_eq!(targets.len(), 2);
        let canonical_root = root.canonicalize().expect("canonicalize root");
        assert!(targets.iter().all(|t| t.starts_with(&canonical_root)));
        assert!(warnings.is_empty());
    }

    #[test]
    fn resolve_scan_targets_rejects_traversal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut warnings = Vec::new();
        let subs = vec!["../escape".to_string()];
        let targets = resolve_scan_targets(tmp.path(), &subs, &mut warnings);
        assert!(targets.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains(".."));
    }

    #[test]
    fn resolve_scan_targets_skips_missing_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut warnings = Vec::new();
        let subs = vec!["does-not-exist".to_string()];
        let targets = resolve_scan_targets(tmp.path(), &subs, &mut warnings);
        assert!(targets.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("not a directory"));
    }

    // ── relative_path_string and path_to_string ──────────────────────────────

    #[test]
    fn relative_path_string_strips_root_prefix() {
        let path = Path::new("/tmp/project/src/lib.rs");
        let root = Path::new("/tmp/project");
        let rel = relative_path_string(path, root);
        assert_eq!(rel, "src/lib.rs");
    }

    #[test]
    fn relative_path_string_falls_back_to_full_path() {
        // When path is not under root, fall back to path itself
        let path = Path::new("/other/dir/file.rs");
        let root = Path::new("/tmp/project");
        let rel = relative_path_string(path, root);
        // Should not panic; returns path representation
        assert!(!rel.is_empty());
    }

    // ── find_duplicate_groups ────────────────────────────────────────────────

    #[test]
    fn find_duplicate_groups_returns_empty_for_unique_hashes() {
        use sloc_languages::{Language, ParseMode, RawLineCounts};
        let make_rec = |hash: u64, path: &str| FileRecord {
            path: path.into(),
            relative_path: path.into(),
            language: Some(Language::Rust),
            size_bytes: 10,
            detected_encoding: Some("utf-8".into()),
            raw_line_categories: RawLineCounts::default(),
            effective_counts: EffectiveCounts::default(),
            status: FileStatus::AnalyzedExact,
            warnings: vec![],
            generated: false,
            minified: false,
            vendor: false,
            parse_mode: Some(ParseMode::Lexical),
            submodule: None,
            coverage: None,
            style_analysis: None,
            cyclomatic_complexity: None,
            lsloc: None,
            commit_count: None,
            last_commit_date: None,
            ownership: None,
            content_hash: hash,
        };
        let analyzed = vec![make_rec(111, "a.rs"), make_rec(222, "b.rs")];
        let groups = find_duplicate_groups(&analyzed);
        assert!(groups.is_empty());
    }

    #[test]
    fn find_duplicate_groups_returns_group_for_same_hash() {
        use sloc_languages::{Language, ParseMode, RawLineCounts};
        let make_rec = |hash: u64, path: &str| FileRecord {
            path: path.into(),
            relative_path: path.into(),
            language: Some(Language::Rust),
            size_bytes: 10,
            detected_encoding: Some("utf-8".into()),
            raw_line_categories: RawLineCounts::default(),
            effective_counts: EffectiveCounts::default(),
            status: FileStatus::AnalyzedExact,
            warnings: vec![],
            generated: false,
            minified: false,
            vendor: false,
            parse_mode: Some(ParseMode::Lexical),
            submodule: None,
            coverage: None,
            style_analysis: None,
            cyclomatic_complexity: None,
            lsloc: None,
            commit_count: None,
            last_commit_date: None,
            ownership: None,
            content_hash: hash,
        };
        let analyzed = vec![
            make_rec(999, "a.rs"),
            make_rec(999, "b.rs"),
            make_rec(123, "c.rs"),
        ];
        let groups = find_duplicate_groups(&analyzed);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 2);
    }

    fn rec_with_ownership(path: &str, owns: &[(u32, u64)]) -> FileRecord {
        use sloc_languages::{Language, ParseMode, RawLineCounts};
        let ownership = owns
            .iter()
            .map(|&(author_id, code)| FileOwnership {
                author_id,
                counts: AuthorLineCounts {
                    code_lines: code,
                    comment_lines: 0,
                    blank_lines: 0,
                    total_lines: code,
                },
            })
            .collect();
        FileRecord {
            path: path.into(),
            relative_path: path.into(),
            language: Some(Language::Rust),
            size_bytes: 10,
            detected_encoding: Some("utf-8".into()),
            raw_line_categories: RawLineCounts::default(),
            effective_counts: EffectiveCounts::default(),
            status: FileStatus::AnalyzedExact,
            warnings: vec![],
            generated: false,
            minified: false,
            vendor: false,
            parse_mode: Some(ParseMode::Lexical),
            submodule: None,
            coverage: None,
            style_analysis: None,
            cyclomatic_complexity: None,
            lsloc: None,
            commit_count: None,
            last_commit_date: None,
            ownership: Some(ownership),
            content_hash: 0,
        }
    }

    fn scoped_author(id: u32, name: &str) -> Author {
        Author {
            id,
            canonical_name: name.into(),
            canonical_email: format!("{name}@example.com"),
            aliases: vec![],
            counts: AuthorLineCounts::default(),
            commit_count: 0,
        }
    }

    #[test]
    fn scope_authors_to_records_recomputes_and_remaps() {
        // Parent has three authors; the subset only references ids 0 and 2.
        let parent = vec![
            scoped_author(0, "Alice"),
            scoped_author(1, "Bob"),
            scoped_author(2, "Carol"),
        ];
        // Carol owns more code in the subset than Alice, so she must rank first (new id 0).
        let mut records = vec![
            rec_with_ownership("x.rs", &[(0, 10), (2, 40)]),
            rec_with_ownership("y.rs", &[(2, 5)]),
        ];
        let scoped = scope_authors_to_records(&parent, &mut records);

        assert_eq!(scoped.len(), 2, "only referenced authors survive");
        assert_eq!(scoped[0].canonical_name, "Carol");
        assert_eq!(scoped[0].counts.code_lines, 45);
        assert_eq!(scoped[1].canonical_name, "Alice");
        assert_eq!(scoped[1].counts.code_lines, 10);

        // Ownership ids are remapped to the compact, scoped indices.
        let x_owner_ids: Vec<u32> = records[0]
            .ownership
            .as_ref()
            .unwrap()
            .iter()
            .map(|o| o.author_id)
            .collect();
        assert!(x_owner_ids.contains(&0), "Carol -> new id 0");
        assert!(x_owner_ids.contains(&1), "Alice -> new id 1");
    }

    #[test]
    fn scope_authors_to_records_empty_when_no_ownership() {
        let parent = vec![scoped_author(0, "Alice")];
        let mut records = vec![{
            let mut r = rec_with_ownership("x.rs", &[]);
            r.ownership = None;
            r
        }];
        assert!(scope_authors_to_records(&parent, &mut records).is_empty());
    }

    #[test]
    fn current_branch_reads_head_ref() {
        // A HEAD ref beats any CI env var, so this is deterministic under parallel test runs.
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/feature-x\n").unwrap();
        assert_eq!(current_branch(dir.path()).as_deref(), Some("feature-x"));
    }

    #[test]
    fn find_duplicate_groups_ignores_zero_hash() {
        use sloc_languages::{Language, ParseMode, RawLineCounts};
        let make_rec = |hash: u64, path: &str| FileRecord {
            path: path.into(),
            relative_path: path.into(),
            language: Some(Language::Rust),
            size_bytes: 10,
            detected_encoding: Some("utf-8".into()),
            raw_line_categories: RawLineCounts::default(),
            effective_counts: EffectiveCounts::default(),
            status: FileStatus::AnalyzedExact,
            warnings: vec![],
            generated: false,
            minified: false,
            vendor: false,
            parse_mode: Some(ParseMode::Lexical),
            submodule: None,
            coverage: None,
            style_analysis: None,
            cyclomatic_complexity: None,
            lsloc: None,
            commit_count: None,
            last_commit_date: None,
            ownership: None,
            content_hash: hash,
        };
        // hash=0 means "not computed" — must be excluded from duplicate detection
        let analyzed = vec![make_rec(0, "a.rs"), make_rec(0, "b.rs")];
        let groups = find_duplicate_groups(&analyzed);
        assert!(
            groups.is_empty(),
            "zero-hash files must not be grouped as duplicates"
        );
    }

    // ── detect_submodules ────────────────────────────────────────────────────

    #[test]
    fn detect_submodules_no_gitmodules_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let result = detect_submodules(dir.path());
        assert!(result.is_empty());
    }

    #[test]
    fn detect_submodules_parses_gitmodules_file() {
        let dir = tempfile::tempdir().unwrap();
        let content = "[submodule \"vendor/lib\"]\n\tpath = vendor/lib\n\turl = https://github.com/example/lib.git\n";
        std::fs::write(dir.path().join(".gitmodules"), content).unwrap();
        let result = detect_submodules(dir.path());
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, "vendor/lib");
    }

    // ── write_json / read_json roundtrip ─────────────────────────────────────

    #[test]
    fn write_json_read_json_roundtrip() {
        use chrono::Utc;
        use sloc_config::AppConfig;
        use sloc_languages::{Language, ParseMode, RawLineCounts};
        let dir = tempfile::tempdir().unwrap();
        let run = AnalysisRun {
            tool: ToolMetadata {
                name: "sloc".into(),
                version: "0.0.1".into(),
                run_id: "test-roundtrip".into(),
                timestamp_utc: Utc::now(),
            },
            environment: EnvironmentMetadata {
                operating_system: "test".into(),
                architecture: "x86_64".into(),
                runtime_mode: "test".into(),
                initiator_username: "tester".into(),
                initiator_hostname: "testhost".into(),
                ci_name: None,
            },
            effective_configuration: AppConfig::default(),
            input_roots: vec!["/tmp/test".into()],
            summary_totals: SummaryTotals {
                files_analyzed: 1,
                code_lines: 5,
                ..SummaryTotals::default()
            },
            totals_by_language: vec![],
            per_file_records: vec![FileRecord {
                path: "a.rs".into(),
                relative_path: "a.rs".into(),
                language: Some(Language::Rust),
                size_bytes: 50,
                detected_encoding: Some("utf-8".into()),
                raw_line_categories: RawLineCounts {
                    code_only_lines: 5,
                    ..RawLineCounts::default()
                },
                effective_counts: EffectiveCounts {
                    code_lines: 5,
                    ..EffectiveCounts::default()
                },
                status: FileStatus::AnalyzedExact,
                warnings: vec![],
                generated: false,
                minified: false,
                vendor: false,
                parse_mode: Some(ParseMode::Lexical),
                submodule: None,
                coverage: None,
                style_analysis: None,
                cyclomatic_complexity: None,
                lsloc: None,
                commit_count: None,
                last_commit_date: None,
                ownership: None,
                content_hash: 0,
            }],
            skipped_file_records: vec![],
            warnings: vec![],
            submodule_summaries: vec![],
            git_commit_short: Some("abc1234".into()),
            git_branch: Some("main".into()),
            git_commit_long: None,
            git_commit_author: None,
            git_tags: None,
            git_nearest_tag: None,
            git_commit_date: None,
            git_remote_url: None,
            style_summary: None,
            cocomo: None,
            uloc: 0,
            dryness_pct: None,
            duplicate_groups: vec![],
            duplicates_excluded: 0,
            authors: Vec::new(),
            coverage_diagnostics: None,
            branch_activity: None,
        };
        let json_path = dir.path().join("test.json");
        write_json(&run, &json_path).unwrap();
        let loaded = read_json(&json_path).unwrap();
        assert_eq!(loaded.summary_totals.files_analyzed, 1);
        assert_eq!(loaded.summary_totals.code_lines, 5);
        assert_eq!(loaded.git_commit_short.as_deref(), Some("abc1234"));
        assert_eq!(loaded.git_branch.as_deref(), Some("main"));
        assert_eq!(loaded.per_file_records.len(), 1);
    }

    // ── detect_ci_system ─────────────────────────────────────────────────────

    #[test]
    fn detect_ci_system_returns_none_without_env_vars() {
        // Remove known CI env vars so detection returns None
        for var in &[
            "JENKINS_URL",
            "JENKINS_HOME",
            "BUILD_URL",
            "GITHUB_ACTIONS",
            "GITLAB_CI",
            "CIRCLECI",
            "TRAVIS",
            "TF_BUILD",
            "TEAMCITY_VERSION",
        ] {
            // FIXME: Audit that the environment access only happens in single-threaded code.
            unsafe { std::env::remove_var(var) };
        }
        // Result depends on test runner env; just assert no panic
        let _ = detect_ci_system();
    }

    // ── resolve_git_file_pointer ──────────────────────────────────────────────

    #[test]
    fn resolve_git_file_pointer_valid_absolute_gitdir() {
        let dir = tempfile::tempdir().unwrap();
        // Create a real target directory (the "real" git dir)
        let real_git = dir.path().join("real.git");
        fs::create_dir_all(&real_git).unwrap();
        fs::write(real_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        // Write a .git file pointing at the real git dir
        let git_file = dir.path().join(".git");
        fs::write(&git_file, format!("gitdir: {}\n", real_git.display())).unwrap();

        let result = resolve_git_file_pointer(&git_file, dir.path());
        // Should resolve to the real git dir (or its canonicalized form)
        assert!(
            result.is_some(),
            "should resolve a valid absolute gitdir pointer"
        );
        assert!(result.unwrap().is_dir());
    }

    #[test]
    fn resolve_git_file_pointer_missing_gitdir_prefix_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let git_file = dir.path().join(".git");
        fs::write(&git_file, "not a gitdir line\n").unwrap();
        assert!(resolve_git_file_pointer(&git_file, dir.path()).is_none());
    }

    #[test]
    fn resolve_git_file_pointer_unreadable_path_returns_none() {
        assert!(
            resolve_git_file_pointer(
                Path::new("/nonexistent/__sloc_test_git_file__"),
                Path::new("/nonexistent")
            )
            .is_none()
        );
    }

    #[test]
    fn resolve_git_file_pointer_nonexistent_target_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let git_file = dir.path().join(".git");
        fs::write(&git_file, "gitdir: /nonexistent/__sloc_fake_gitdir_xyz__\n").unwrap();
        // Target does not exist → returns None
        assert!(resolve_git_file_pointer(&git_file, dir.path()).is_none());
    }

    #[test]
    fn resolve_git_file_pointer_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let real_git = dir.path().join("real_git_dir");
        fs::create_dir_all(&real_git).unwrap();
        fs::write(real_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let git_file = dir.path().join(".git");
        // Relative path — should be resolved relative to base_dir
        fs::write(&git_file, "gitdir: real_git_dir\n").unwrap();
        let result = resolve_git_file_pointer(&git_file, dir.path());
        assert!(result.is_some());
    }

    #[test]
    fn resolve_git_file_pointer_rejects_non_git_directory() {
        // A pointer that resolves to a real directory without a HEAD must not be
        // followed — otherwise a crafted .git file could aim metadata reads at
        // an arbitrary host directory.
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("not_a_git_dir");
        fs::create_dir_all(&plain).unwrap();
        let git_file = dir.path().join(".git");
        fs::write(&git_file, format!("gitdir: {}\n", plain.display())).unwrap();
        assert!(resolve_git_file_pointer(&git_file, dir.path()).is_none());
    }

    // ── resolve_ref ──────────────────────────────────────────────────────────

    #[test]
    fn resolve_ref_rejects_traversal_refnames() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path();
        // Plant a hex-shaped secret two levels up from the git dir.
        let secret = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        fs::write(git_dir.join("secret"), format!("{secret}\n")).unwrap();
        // A crafted HEAD refname using `..` must not escape the git dir.
        assert!(resolve_ref(git_dir, "../secret").is_none());
        assert!(resolve_ref(git_dir, "refs/../../secret").is_none());
        assert!(resolve_ref(git_dir, "/etc/hostname").is_none());
        assert!(resolve_ref(git_dir, "refs\\heads\\main").is_none());
    }

    #[test]
    fn redact_url_credentials_strips_userinfo() {
        assert_eq!(
            redact_url_credentials("https://user:token@github.com/a/b.git"),
            "https://github.com/a/b.git"
        );
        assert_eq!(
            redact_url_credentials("https://github.com/a/b.git"),
            "https://github.com/a/b.git"
        );
        assert_eq!(
            redact_url_credentials("git@github.com:a/b.git"),
            "github.com:a/b.git"
        );
        // No userinfo, no path.
        assert_eq!(
            redact_url_credentials("https://user:pw@host:8443"),
            "https://host:8443"
        );
    }

    #[test]
    fn resolve_ref_from_loose_file() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path();
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        let sha = "abc1234567890abcdef1234567890abcdef123456";
        fs::write(git_dir.join("refs/heads/main"), format!("{sha}\n")).unwrap();

        let result = resolve_ref(git_dir, "refs/heads/main");
        assert_eq!(result.as_deref(), Some(sha));
    }

    #[test]
    fn resolve_ref_from_packed_refs() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path();
        let sha = "def5678def5678def5678def5678def5678def56";
        fs::write(
            git_dir.join("packed-refs"),
            format!("# pack-refs with: peeled fully-peeled sorted\n{sha} refs/heads/feature\n"),
        )
        .unwrap();

        let result = resolve_ref(git_dir, "refs/heads/feature");
        assert_eq!(result.as_deref(), Some(sha));
    }

    #[test]
    fn resolve_ref_not_found_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let result = resolve_ref(dir.path(), "refs/heads/nonexistent-branch-xyz");
        assert!(result.is_none());
    }

    #[test]
    fn resolve_ref_packed_refs_skips_comment_and_peeled() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path();
        let sha = "aaa1111aaa1111aaa1111aaa1111aaa1111aaa11";
        fs::write(
            git_dir.join("packed-refs"),
            format!("# comment\n^peeled-object-sha\n{sha} refs/tags/v1.0\n"),
        )
        .unwrap();

        let result = resolve_ref(git_dir, "refs/tags/v1.0");
        assert_eq!(result.as_deref(), Some(sha));
    }

    #[test]
    fn resolve_ref_loose_sha_too_short_falls_through_to_packed() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path();
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        // Write an invalid (too short) SHA to the loose file
        fs::write(git_dir.join("refs/heads/main"), "short\n").unwrap();
        // No packed-refs → None
        let result = resolve_ref(git_dir, "refs/heads/main");
        assert!(result.is_none());
    }

    // ── read_git_remote_url ───────────────────────────────────────────────────

    #[test]
    fn read_git_remote_url_parses_origin_url() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(
            git_dir.join("config"),
            "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = https://github.com/org/repo.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
        )
        .unwrap();
        let url = read_git_remote_url(&git_dir);
        assert_eq!(url.as_deref(), Some("https://github.com/org/repo.git"));
    }

    #[test]
    fn read_git_remote_url_no_config_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        // No config file
        let url = read_git_remote_url(&git_dir);
        assert!(url.is_none());
    }

    // ── detect_git_for_run — HEAD edge cases ──────────────────────────────────

    #[test]
    fn detect_git_for_run_no_git_dir_returns_default() {
        let dir = tempfile::tempdir().unwrap();
        // No .git directory or file
        let info = detect_git_for_run(dir.path());
        assert!(info.commit_long.is_none());
    }

    #[test]
    fn detect_git_for_run_unreadable_head_returns_default() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        // .git directory exists but no HEAD file → read fails → early return
        let info = detect_git_for_run(dir.path());
        assert!(info.commit_long.is_none());
    }

    #[test]
    fn detect_git_for_run_detached_head_with_sha() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        // Exactly 40 hex chars — the code checks len >= 40 and takes [..40]
        let sha = "abc1234567890abcdef1234567890abcdef12345";
        fs::write(git_dir.join("HEAD"), sha).unwrap();
        let info = detect_git_for_run(dir.path());
        // Detached HEAD — commit_long should be the first 40 chars of HEAD
        assert_eq!(info.commit_long.as_deref(), Some(sha));
        assert_eq!(info.commit_short.as_deref(), Some("abc1234"));
    }

    #[test]
    fn detect_git_for_run_with_packed_ref() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        // HEAD points to a ref resolved via packed-refs
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let sha = "deadbeef00000000000000000000000000000000";
        fs::write(
            git_dir.join("packed-refs"),
            format!("# pack-refs\n{sha} refs/heads/main\n"),
        )
        .unwrap();
        let info = detect_git_for_run(dir.path());
        assert_eq!(info.commit_long.as_deref(), Some(sha));
        assert_eq!(info.branch.as_deref(), Some("main"));
    }

    #[test]
    fn detect_git_for_run_reads_origin_remote_url() {
        // A .git/config with an [remote "origin"] section exercises
        // read_git_remote_url + parse_url_line, which the dir-only tests miss.
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        let sha = "deadbeef00000000000000000000000000000000";
        fs::write(git_dir.join("HEAD"), sha).unwrap();
        fs::write(
            git_dir.join("config"),
            "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = https://example.com/repo.git\n\tfetch = +refs/heads/*\n",
        )
        .unwrap();
        let info = detect_git_for_run(dir.path());
        assert_eq!(
            info.remote_url.as_deref(),
            Some("https://example.com/repo.git")
        );
    }

    #[test]
    fn detect_git_for_run_follows_git_file_worktree_pointer() {
        // A worktree/submodule uses a `.git` *file* (not dir) containing
        // `gitdir: <path>`. This drives find_git_dir's is_file branch and
        // resolve_git_file_pointer, resolving to the real git data directory.
        let tmp = tempfile::tempdir().unwrap();
        let gitdata = tmp.path().join("gitdata");
        fs::create_dir_all(&gitdata).unwrap();
        let sha = "abc1234567890abcdef1234567890abcdef12345";
        fs::write(gitdata.join("HEAD"), sha).unwrap();

        let project = tmp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        // Forward-slash path is normalised to the OS separator by the resolver.
        let pointer = format!("gitdir: {}\n", gitdata.to_string_lossy().replace('\\', "/"));
        fs::write(project.join(".git"), pointer).unwrap();

        let info = detect_git_for_run(&project);
        assert_eq!(info.commit_long.as_deref(), Some(sha));
    }

    // ── ci_branch_from_env ───────────────────────────────────────────────────

    // Note: ci_branch_from_env env-var tests share a mutex to avoid parallel interference.
    use std::sync::{Mutex, OnceLock};
    static CI_ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    fn ci_env_lock() -> std::sync::MutexGuard<'static, ()> {
        CI_ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    fn clear_branch_env_vars() {
        for v in &[
            "BRANCH_NAME",
            "GIT_BRANCH",
            "GITHUB_REF_NAME",
            "CI_COMMIT_BRANCH",
            "CIRCLE_BRANCH",
            "TRAVIS_BRANCH",
            "BUILD_SOURCEBRANCH",
        ] {
            // FIXME: Audit that the environment access only happens in single-threaded code.
            unsafe { std::env::remove_var(v) };
        }
    }

    #[test]
    fn ci_branch_from_env_strips_refs_heads_prefix() {
        let _lock = ci_env_lock();
        clear_branch_env_vars();
        // Azure DevOps sets BUILD_SOURCEBRANCH = "refs/heads/main"
        // FIXME: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var("BUILD_SOURCEBRANCH", "refs/heads/my-branch") };
        let branch = ci_branch_from_env();
        clear_branch_env_vars();
        assert_eq!(branch.as_deref(), Some("my-branch"));
    }

    #[test]
    fn ci_branch_from_env_strips_origin_prefix() {
        let _lock = ci_env_lock();
        clear_branch_env_vars();
        // FIXME: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var("GIT_BRANCH", "origin/develop") };
        let branch = ci_branch_from_env();
        clear_branch_env_vars();
        assert_eq!(branch.as_deref(), Some("develop"));
    }

    #[test]
    fn ci_branch_from_env_returns_none_for_head() {
        let _lock = ci_env_lock();
        clear_branch_env_vars();
        // "HEAD" is filtered out; with no other vars, should return None
        // FIXME: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var("BRANCH_NAME", "HEAD") };
        let branch = ci_branch_from_env();
        clear_branch_env_vars();
        // HEAD value is filtered → None (or falls through to other vars, but all cleared)
        assert!(branch.is_none(), "HEAD should be filtered, got: {branch:?}");
    }

    // --- Multiple-repository detection -------------------------------------

    /// Create `dir/.git/` so `is_git_root(dir)` is true (plain repo marker).
    fn make_git_dir(dir: &Path) {
        fs::create_dir_all(dir.join(".git")).unwrap();
    }

    #[test]
    fn multi_repo_dir_warns() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for name in ["repo-a", "repo-b", "repo-c"] {
            make_git_dir(&root.join(name));
        }
        let layout = detect_repository_layout(root);
        assert!(!layout.root_is_repo);
        assert_eq!(layout.nested_repos.len(), 3);
        assert!(layout.has_multiple_repos());
    }

    #[test]
    fn repo_with_submodules_does_not_warn() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        make_git_dir(root);
        fs::write(
            root.join(".gitmodules"),
            "[submodule \"vendor/json\"]\n\tpath = vendor/json\n\turl = https://example/json.git\n\
             [submodule \"vendor/gtest\"]\n\tpath = vendor/gtest\n\turl = https://example/gtest.git\n",
        )
        .unwrap();
        // Submodule working trees carry a `.git` *file* pointer, but we prune them
        // by declared path regardless, so a plain marker dir is enough here.
        make_git_dir(&root.join("vendor/json"));
        make_git_dir(&root.join("vendor/gtest"));
        let layout = detect_repository_layout(root);
        assert!(layout.root_is_repo);
        assert!(layout.nested_repos.is_empty());
        assert!(!layout.has_multiple_repos());
    }

    #[test]
    fn format_multi_repo_warning_root_repo_singular_and_truncated() {
        // root_is_repo=true with a single nested repo → the singular "repository"
        // wording. The dir-layout tests never format this branch.
        let one = RepositoryLayout {
            root: PathBuf::from("/proj"),
            root_is_repo: true,
            submodule_paths: vec![],
            nested_repos: vec![PathBuf::from("vendor/foreign")],
        };
        let msg = format_multi_repo_warning(&one);
        assert!(
            msg.contains("1 nested git repository"),
            "singular wording: {msg}"
        );
        assert!(!msg.contains("repositories"), "must not pluralise: {msg}");

        // root_is_repo=true with more than MAX_LISTED (5) nested repos → the
        // "… and N more" truncation plus plural wording.
        let many = RepositoryLayout {
            root: PathBuf::from("/proj"),
            root_is_repo: true,
            submodule_paths: vec![],
            nested_repos: (0..7)
                .map(|i| PathBuf::from(format!("nested-{i}")))
                .collect(),
        };
        let msg = format_multi_repo_warning(&many);
        assert!(
            msg.contains("7 nested git repositories"),
            "plural wording: {msg}"
        );
        assert!(
            msg.contains("and 2 more"),
            "must truncate the listed set: {msg}"
        );
    }

    #[test]
    fn repo_with_vendored_foreign_repo_warns() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        make_git_dir(root); // root is a repo
        make_git_dir(&root.join("vendor/foreign")); // not a declared submodule
        let layout = detect_repository_layout(root);
        assert!(layout.root_is_repo);
        assert_eq!(layout.nested_repos, vec![PathBuf::from("vendor/foreign")]);
        assert!(layout.has_multiple_repos());
    }

    #[test]
    fn single_plain_dir_no_warn() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        let layout = detect_repository_layout(root);
        assert!(!layout.root_is_repo);
        assert!(layout.nested_repos.is_empty());
        assert!(!layout.has_multiple_repos());
    }

    #[test]
    fn analyze_surfaces_multi_repo_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for name in ["repo-a", "repo-b"] {
            let repo = root.join(name);
            make_git_dir(&repo);
            fs::write(repo.join("main.rs"), "fn main() {}\n").unwrap();
        }
        let mut config = AppConfig::default();
        config.discovery.root_paths = vec![root.to_path_buf()];
        let run = analyze(&config, "analyze", None, None).unwrap();
        assert!(
            run.warnings
                .iter()
                .any(|w| w.contains("independent git repositories")),
            "expected multi-repo warning, got: {:?}",
            run.warnings
        );
    }
}
