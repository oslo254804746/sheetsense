#![cfg_attr(test, allow(clippy::unwrap_used))]

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use sheetsense::{
    AnsiOptions, AnyDiffReport, HeaderMode, MoveDisplayStrategy, SheetSense, SheetSenseError,
    TextEncoding,
};

/// Output rendering format supported by the `sheetsense` CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
enum OutputFormat {
    /// CJK-aligned ANSI terminal table (default).
    #[default]
    #[value(name = "ansi")]
    Ansi,
    /// Standalone HTML page with embedded stylesheet and sticky headers.
    #[value(name = "html")]
    Html,
    /// Embeddable `<table class="sheetsense-diff">` HTML fragment.
    #[value(name = "html-fragment", alias = "fragment")]
    HtmlFragment,
    /// GitHub / GitLab PR & MR comment-friendly Markdown pipe table.
    #[value(name = "md", alias = "markdown")]
    Markdown,
    /// Pretty-printed structured JSON diff AST.
    #[value(name = "json")]
    Json,
    /// Daff-compatible Highlighter CSV diff table with collision-free arrows.
    #[value(name = "csv", alias = "highlighter")]
    Csv,
    /// Daff-compatible Highlighter TSV diff table with collision-free arrows.
    #[value(name = "tsv")]
    Tsv,
}

/// Header detection mode configured from CLI flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
enum CliHeaderMode {
    /// Automatically detect the best header row within the first 12 rows and optional metadata prefix rows.
    #[default]
    #[value(name = "auto")]
    Auto,
    /// Explicit single-row header (0-based row index from `--key-row`, default `0`).
    #[value(name = "single")]
    Single,
    /// Explicit multi-row frozen header (`--key-row` + `--frozen-rows`).
    #[value(name = "multi")]
    Multi,
    /// Headerless pure data matrix.
    #[value(name = "none")]
    None,
}

/// Row/column move presentation strategy configured from CLI flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
enum CliMoveStrategy {
    /// Align moved rows/columns at their target position and highlight only modified cells.
    #[default]
    #[value(name = "follow-target", alias = "follow")]
    FollowTarget,
    /// Split moved rows/columns into a deletion at the old index and an insertion at the new index.
    #[value(name = "split-delete-insert", alias = "split")]
    SplitDeleteInsert,
}

impl CliMoveStrategy {
    #[inline]
    const fn into_core(self) -> MoveDisplayStrategy {
        match self {
            Self::FollowTarget => MoveDisplayStrategy::FollowTarget,
            Self::SplitDeleteInsert => MoveDisplayStrategy::SplitDeleteInsert,
        }
    }
}

/// Character encoding selection configured from CLI flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
enum CliEncoding {
    /// Automatic BOM + strict UTF-8 + GB18030 detection (default).
    #[default]
    #[value(name = "auto")]
    Auto,
    /// UTF-8 (strips optional BOM).
    #[value(name = "utf-8", alias = "utf8")]
    Utf8,
    /// UTF-16 Little-Endian.
    #[value(name = "utf-16le", alias = "utf16le")]
    Utf16Le,
    /// UTF-16 Big-Endian.
    #[value(name = "utf-16be", alias = "utf16be")]
    Utf16Be,
    /// GB18030 / GBK / GB2312 Chinese encoding.
    #[value(name = "gb18030", alias = "gbk", alias = "gb2312")]
    Gb18030,
}

impl CliEncoding {
    #[inline]
    const fn into_io(self) -> TextEncoding {
        match self {
            Self::Auto => TextEncoding::Auto,
            Self::Utf8 => TextEncoding::Utf8,
            Self::Utf16Le => TextEncoding::Utf16Le,
            Self::Utf16Be => TextEncoding::Utf16Be,
            Self::Gb18030 => TextEncoding::Gb18030,
        }
    }
}

/// Command-line tabular diff tool and Git external diff driver powered by SheetSense.
#[derive(Debug, Parser)]
#[command(
    name = "sheetsense",
    version,
    about = "Intelligent structural diff tool and Git external diff driver for CSV, TSV, and Excel tables",
    override_usage = "sheetsense [OPTIONS] <OLD> <NEW>\n       sheetsense diff [OPTIONS] <OLD> <NEW>\n       sheetsense --git [OPTIONS] [--] <PATH> <OLD_FILE> <OLD_HEX> <OLD_MODE> <NEW_FILE> <NEW_HEX> <NEW_MODE>"
)]
struct Cli {
    /// Invoke as a Git external diff driver (`<PATH> <OLD_FILE> <OLD_HEX> <OLD_MODE> <NEW_FILE> <NEW_HEX> <NEW_MODE>` or unmerged `<PATH>`).
    #[arg(long = "git")]
    git: bool,

    /// Output format (`ansi`, `html`, `html-fragment`, `md`/`markdown`, `json`, `csv`/`highlighter`, `tsv`).
    #[arg(
        short = 'f',
        long = "output-format",
        value_enum,
        default_value_t = OutputFormat::Ansi,
        value_name = "FORMAT"
    )]
    output_format: OutputFormat,

    /// Write rendered diff output to `<FILE>` instead of stdout.
    #[arg(short = 'o', long = "output", value_name = "FILE")]
    output: Option<PathBuf>,

    /// Explicit single-byte CSV field delimiter (e.g. `,`, `;`, `|`, `tab` / `\t`).
    #[arg(short = 'd', long = "delimiter", value_name = "CHAR")]
    delimiter: Option<String>,

    /// Input character encoding for CSV/TSV files (`auto`, `utf-8`, `utf-16le`, `utf-16be`, `gb18030`/`gbk`).
    #[arg(
        long = "encoding",
        value_enum,
        default_value_t = CliEncoding::Auto,
        value_name = "ENCODING"
    )]
    encoding: CliEncoding,

    /// Fail with exit code 2 when CSV/TSV input contains invalid byte sequences or truncated UTF-16 code units.
    #[arg(long = "strict-encoding")]
    strict_encoding: bool,

    /// Explicit primary key column name(s) (repeatable or comma-separated).
    #[arg(
        short = 'k',
        long = "primary-key",
        value_name = "COL",
        value_delimiter = ','
    )]
    primary_keys: Vec<String>,

    /// Column name(s) to ignore during key indexing and cell comparison (repeatable or comma-separated).
    #[arg(
        short = 'I',
        long = "ignore-column",
        value_name = "COL",
        value_delimiter = ','
    )]
    ignore_columns: Vec<String>,

    /// Header detection strategy (`auto`, `single`, `multi`, `none`).
    #[arg(
        long = "header-mode",
        value_enum,
        default_value_t = CliHeaderMode::Auto,
        value_name = "MODE"
    )]
    header_mode: CliHeaderMode,

    /// 0-based row index holding primary column names (used with `single` or `multi` header mode).
    #[arg(long = "key-row", value_name = "N")]
    key_row: Option<usize>,

    /// Number of leading rows frozen into the header block (enables multi-row frozen headers).
    #[arg(long = "frozen-rows", value_name = "N")]
    frozen_rows: Option<usize>,

    /// Metadata row prefix frozen under `--header-mode auto` (pass `""` to disable).
    #[arg(long = "meta-prefix", default_value = "##", value_name = "PREFIX")]
    meta_prefix: String,

    /// Strategy for displaying moved rows/columns (`follow-target` or `split-delete-insert`).
    #[arg(
        long = "move-strategy",
        value_enum,
        default_value_t = CliMoveStrategy::FollowTarget,
        value_name = "STRATEGY"
    )]
    move_strategy: CliMoveStrategy,

    /// Treat row/sheet order as semantically insignificant (`ordered = false`).
    #[arg(long = "unordered")]
    unordered: bool,

    /// Ignore leading and trailing whitespace when comparing cells and headers.
    #[arg(long = "ignore-whitespace")]
    ignore_whitespace: bool,

    /// Perform case-insensitive cell and header comparisons.
    #[arg(long = "ignore-case")]
    ignore_case: bool,

    /// Non-negative numeric comparison tolerance `epsilon` (e.g. `1e-6`).
    #[arg(long = "epsilon", value_name = "FLOAT")]
    epsilon: Option<f64>,

    /// Number of unchanged context rows retained around diffs when folding rows.
    #[arg(long = "context-rows", default_value_t = 1, value_name = "N")]
    context_rows: usize,

    /// Number of unchanged context columns retained around diffs when folding columns (default: `1`).
    #[arg(long = "context-cols", value_name = "N")]
    context_cols: Option<usize>,

    /// Retain all unchanged rows instead of folding with `...`.
    #[arg(long = "all-rows")]
    all_rows: bool,

    /// Retain all unchanged columns instead of folding with `...`.
    #[arg(long = "all-cols")]
    all_cols: bool,

    /// Filter comparison to a single worksheet name in Excel/ODS workbooks.
    #[arg(long = "sheet", value_name = "NAME")]
    sheet: Option<String>,

    /// Disable ANSI SGR color escape sequences (also respects non-empty `NO_COLOR` env var).
    #[arg(long = "no-color")]
    no_color: bool,

    /// Exit with status code `1` if differences exist and `0` if identical (like `git diff --exit-code`).
    #[arg(long = "exit-code")]
    exit_code: bool,

    /// Positional arguments (`<OLD> <NEW>`, `diff <OLD> <NEW>`, or Git external diff parameters).
    #[arg(value_name = "ARGS")]
    args: Vec<OsString>,
}

/// Resolved file comparison target after interpreting subcommand shorthand or `--git` protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InvocationTarget {
    /// Standard 2-file comparison (`sheetsense diff <OLD> <NEW>` or `sheetsense <OLD> <NEW>`).
    Standard {
        old_path: PathBuf,
        new_path: PathBuf,
    },
    /// Git external diff driver 7–9 argument invocation (`sheetsense --git <PATH> <OLD_FILE> ...`).
    GitDriver {
        logical_path: PathBuf,
        old_path: Option<PathBuf>,
        new_path: Option<PathBuf>,
        rename_to: Option<PathBuf>,
        xfrm_msg: Option<String>,
    },
    /// Git external diff driver 1-argument invocation on an unmerged conflict path (`* Unmerged path <PATH>`).
    GitUnmerged { path: PathBuf },
}

/// Typed CLI error hierarchy.
#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error("{0}")]
    Usage(String),

    #[error(transparent)]
    Diff(#[from] SheetSenseError),

    #[error("failed to write output to `{path}`: {source}")]
    OutputWrite {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to write to stdout: {0}")]
    StdoutWrite(#[source] io::Error),
}

const GIT_VALUE_LONG_OPTS: &[&str] = &[
    "--output-format",
    "--output",
    "--delimiter",
    "--encoding",
    "--primary-key",
    "--ignore-column",
    "--header-mode",
    "--key-row",
    "--frozen-rows",
    "--meta-prefix",
    "--move-strategy",
    "--epsilon",
    "--context-rows",
    "--context-cols",
    "--sheet",
];

const GIT_BOOL_LONG_OPTS: &[&str] = &[
    "--git",
    "--strict-encoding",
    "--unordered",
    "--ignore-whitespace",
    "--ignore-case",
    "--all-rows",
    "--all-cols",
    "--no-color",
    "--exit-code",
    "--help",
    "--version",
];

const GIT_VALUE_SHORT_OPTS: &[u8] = b"fodkI";

fn looks_like_git_mode(arg: &OsStr) -> bool {
    let Some(s) = arg.to_str() else {
        return false;
    };
    if matches!(s, "." | "000000" | "040000" | "120000" | "160000") {
        return true;
    }
    s.len() == 6 && s.starts_with("100") && s.bytes().all(|b| (b'0'..=b'7').contains(&b))
}

fn looks_like_git_hex(arg: &OsStr) -> bool {
    let Some(s) = arg.to_str() else {
        return false;
    };
    if s == "." {
        return true;
    }
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn matches_git_7_sig(raw: &[OsString], start: usize) -> bool {
    start + 7 <= raw.len()
        && looks_like_git_hex(&raw[start + 2])
        && looks_like_git_mode(&raw[start + 3])
        && looks_like_git_hex(&raw[start + 5])
        && looks_like_git_mode(&raw[start + 6])
}

fn looks_like_git_xfrm_msg(arg: &OsStr) -> bool {
    let Some(s) = arg.to_str() else {
        return false;
    };
    s.contains('\n')
        || s.starts_with("similarity index ")
        || s.starts_with("dissimilarity index ")
        || s.starts_with("rename from ")
        || s.starts_with("copy from ")
        || s.starts_with("old mode ")
        || s.starts_with("new mode ")
}

fn is_output_opt(s: &str) -> bool {
    s == "-o"
        || s == "--output"
        || s.starts_with("--output=")
        || (s.len() > 2 && s.as_bytes()[0] == b'-' && s.as_bytes()[1] == b'o')
}

fn is_help_or_version_opt(arg: &OsStr) -> bool {
    matches!(arg.to_str(), Some("-h" | "--help" | "-V" | "--version"))
}

fn is_valid_cli_output_format_token(val: &str) -> bool {
    matches!(
        val,
        "ansi"
            | "html"
            | "html-fragment"
            | "fragment"
            | "md"
            | "markdown"
            | "json"
            | "csv"
            | "highlighter"
            | "tsv"
    )
}

/// Returns `(tokens_consumed, is_complete)` if `raw[idx]` is a known CLI option.
fn known_opt_span(raw: &[OsString], idx: usize) -> Option<(usize, bool)> {
    let s = raw.get(idx)?.to_str()?;
    if !s.starts_with('-') || s == "-" || s == "--" {
        return None;
    }
    if GIT_BOOL_LONG_OPTS.contains(&s) || s == "-h" || s == "-V" {
        return Some((1, true));
    }
    if GIT_VALUE_LONG_OPTS.contains(&s) {
        return if idx + 1 < raw.len() {
            Some((2, true))
        } else {
            Some((1, false))
        };
    }
    if GIT_VALUE_LONG_OPTS.iter().any(|opt| {
        s.strip_prefix(opt)
            .is_some_and(|rest| rest.starts_with('='))
    }) {
        return Some((1, true));
    }
    if s.len() >= 2 && s.as_bytes()[0] == b'-' && s.as_bytes()[1] != b'-' {
        let short_ch = s.as_bytes()[1];
        if GIT_VALUE_SHORT_OPTS.contains(&short_ch) {
            if s.len() == 2 {
                return if idx + 1 < raw.len() {
                    Some((2, true))
                } else {
                    Some((1, false))
                };
            }
            return Some((1, true));
        }
    }
    None
}

fn is_complete_known_opt_prefix_with_git(slice: &[OsString]) -> bool {
    let mut i = 0usize;
    let mut has_git = false;
    while i < slice.len() {
        if slice[i] == "--git" {
            has_git = true;
        }
        let Some((span, complete)) = known_opt_span(slice, i) else {
            return false;
        };
        if !complete || i + span > slice.len() {
            return false;
        }
        i += span;
    }
    has_git
}

/// Parses trailing tokens after a matched 7-arg Git signature as non-output CLI options.
///
/// Security invariant (`N-01`): NEVER extracts `-o` / `--output` after the 7-arg Git signature,
/// and never misinterprets Git's 8/9-arg rename/copy tail (`[rename_to, xfrm_msg]`) as options.
fn parse_trailing_cli_opts(tail: &[OsString]) -> Option<Vec<OsString>> {
    if tail.is_empty() {
        return Some(Vec::new());
    }
    if tail.len() == 2 && looks_like_git_xfrm_msg(&tail[1]) {
        return None;
    }

    let mut out = Vec::with_capacity(tail.len());
    let mut i = 0usize;
    while i < tail.len() {
        let s = tail[i].to_str()?;
        if is_output_opt(s) {
            return None;
        }
        if !s.starts_with('-') || s == "-" || s == "--" {
            return None;
        }
        if GIT_BOOL_LONG_OPTS.contains(&s) || s == "-h" || s == "-V" {
            out.push(tail[i].clone());
            i += 1;
            continue;
        }
        if GIT_VALUE_LONG_OPTS.contains(&s) {
            out.push(tail[i].clone());
            if let Some(val) = tail.get(i + 1) {
                if looks_like_git_xfrm_msg(val) {
                    return None;
                }
                out.push(val.clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if GIT_VALUE_LONG_OPTS.iter().any(|opt| {
            s.strip_prefix(opt)
                .is_some_and(|rest| rest.starts_with('='))
        }) {
            out.push(tail[i].clone());
            i += 1;
            continue;
        }
        if s.len() >= 2 && s.as_bytes()[0] == b'-' && s.as_bytes()[1] != b'-' {
            let short_ch = s.as_bytes()[1];
            if GIT_VALUE_SHORT_OPTS.contains(&short_ch) {
                if s.len() == 2 {
                    out.push(tail[i].clone());
                    if let Some(val) = tail.get(i + 1) {
                        if looks_like_git_xfrm_msg(val) {
                            return None;
                        }
                        out.push(val.clone());
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                let glued = &s[2..];
                let plausible = match short_ch {
                    b'f' => is_valid_cli_output_format_token(glued),
                    b'd' => parse_cli_delimiter(glued).is_ok(),
                    _ => false,
                };
                if plausible {
                    out.push(tail[i].clone());
                    i += 1;
                    continue;
                }
                return None;
            }
        }
        return None;
    }
    Some(out)
}

/// Walks leading known CLI options from `raw[1..]` and finds the furthest start index `git_start`
/// where a valid 7-arg Git signature begins while preserving `--git` in the option set.
fn find_git_7_after_leading_opts(raw: &[OsString]) -> Option<usize> {
    let mut i = 1usize;
    let mut matched = None;
    while i < raw.len() {
        if matches_git_7_sig(raw, i) {
            let git_in_prefix = raw[1..i].iter().any(|a| a == "--git");
            let git_in_tail = parse_trailing_cli_opts(&raw[i + 7..])
                .is_some_and(|opts| opts.iter().any(|a| a == "--git"));
            if git_in_prefix || git_in_tail {
                matched = Some(i);
            }
        }
        let Some((span, complete)) = known_opt_span(raw, i) else {
            break;
        };
        if !complete || i + span > raw.len() {
            break;
        }
        i += span;
    }
    matched
}

/// Pre-processes raw CLI arguments when `--git` is active so repository paths starting with `-`
/// (e.g. `-table.csv`, `-f`, `--output=x.csv`, `--`), mode-like filenames (`202401`, `100644`),
/// 8/9-arg Git rename destinations (`-ovictim.csv`, `--output=victim.csv`), and 1-arg unmerged
/// conflict paths (`-oconf.csv`, `-dconf.csv`, `-fconf.csv`, `--`) are never misinterpreted as
/// CLI flags (`N-01`, `N-11`, `P1-12`).
fn preprocess_git_cli_args<I, T>(raw_iter: I) -> Vec<OsString>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let raw: Vec<OsString> = raw_iter.into_iter().map(Into::into).collect();
    if raw.len() <= 1 {
        return raw;
    }

    let first_dashdash = raw[1..]
        .iter()
        .position(|arg| arg == "--")
        .map(|off| off + 1);
    let scan_end = first_dashdash.unwrap_or(raw.len());
    let has_git_before_dd = raw[1..scan_end].iter().any(|arg| arg == "--git");
    if !has_git_before_dd {
        return raw;
    }

    let git_start = find_git_7_after_leading_opts(&raw);

    if let Some(dd) = first_dashdash {
        let dd_is_git_payload = git_start.is_some_and(|start| {
            (start..start + 7).contains(&dd)
                || (dd == start + 7
                    && raw.len() == start + 9
                    && looks_like_git_xfrm_msg(&raw[start + 8]))
        });
        let dd_is_unmerged_path = git_start.is_none()
            && dd == raw.len() - 1
            && raw.len() >= 3
            && is_complete_known_opt_prefix_with_git(&raw[1..dd]);
        if !dd_is_git_payload && !dd_is_unmerged_path {
            return raw;
        }
    }

    if let Some(start) = git_start {
        let mut opt_args: Vec<OsString> = raw[1..start].to_vec();
        let mut pos_args: Vec<OsString> = Vec::with_capacity(9);
        pos_args.extend_from_slice(&raw[start..start + 7]);

        let tail = &raw[start + 7..];
        if !tail.is_empty() {
            if let Some(trailing_opts) = parse_trailing_cli_opts(tail) {
                opt_args.extend(trailing_opts);
            } else {
                pos_args.extend_from_slice(tail);
            }
        }

        let mut out = Vec::with_capacity(1 + opt_args.len() + 1 + pos_args.len());
        out.push(raw[0].clone());
        out.extend(opt_args);
        out.push(OsString::from("--"));
        out.extend(pos_args);
        return out;
    }

    // 1-arg unmerged conflict invocation (`Case 126`): when all preceding tokens form a complete
    // known CLI option prefix containing `--git`, the sole final token (even `-oconf.csv`,
    // `-dconf.csv`, `-fconf.csv`, `--output=conf.csv`, `-kconf.csv`, or `--`) is `<PATH>`.
    if raw.len() >= 3
        && !is_help_or_version_opt(&raw[raw.len() - 1])
        && is_complete_known_opt_prefix_with_git(&raw[1..raw.len() - 1])
    {
        let last_idx = raw.len() - 1;
        let mut out = Vec::with_capacity(raw.len() + 1);
        out.push(raw[0].clone());
        out.extend_from_slice(&raw[1..last_idx]);
        out.push(OsString::from("--"));
        out.push(raw[last_idx].clone());
        return out;
    }

    let mut opt_args: Vec<OsString> = Vec::with_capacity(raw.len());
    let mut pos_args: Vec<OsString> = Vec::with_capacity(9);
    let mut idx = 1usize;

    while idx < raw.len() {
        let Some(s) = raw[idx].to_str() else {
            pos_args.push(raw[idx].clone());
            idx += 1;
            continue;
        };
        if !s.starts_with('-') || s == "-" {
            pos_args.push(raw[idx].clone());
            idx += 1;
            continue;
        }
        if let Some((span, _)) = known_opt_span(&raw, idx) {
            // Security invariant (`N-01`): once positional arguments have started in `--git` mode,
            // never extract `-o` / `--output` as an output file flag.
            if pos_args.is_empty() || !is_output_opt(s) {
                opt_args.extend_from_slice(&raw[idx..idx + span]);
                idx += span;
                continue;
            }
        }
        // Unknown dash-prefixed token before an immediate 7-arg Git signature is a mistyped flag
        // (e.g. `--no-colour`); otherwise treat it as a positional file path (`-table.csv`).
        if pos_args.is_empty() && matches_git_7_sig(&raw, idx + 1) {
            opt_args.push(raw[idx].clone());
            idx += 1;
            continue;
        }
        pos_args.push(raw[idx].clone());
        idx += 1;
    }

    if pos_args.is_empty() {
        return raw;
    }

    let mut out = Vec::with_capacity(1 + opt_args.len() + 1 + pos_args.len());
    out.push(raw[0].clone());
    out.extend(opt_args);
    out.push(OsString::from("--"));
    out.extend(pos_args);
    out
}

fn parse_cli_delimiter(raw: &str) -> Result<u8, CliError> {
    match raw {
        "\\t" | "tab" | "TAB" => Ok(b'\t'),
        "space" | "SPACE" => Ok(b' '),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b == b'\n' || b == b'\r' || b == b'"' {
                Err(CliError::Usage(format!(
                    "invalid `--delimiter` `{raw}`: delimiter cannot be a newline or double quote"
                )))
            } else {
                Ok(b)
            }
        }
        _ => Err(CliError::Usage(format!(
            "invalid `--delimiter` `{raw}`: expected a single ASCII character (e.g. `,`, `;`, `|`) or `tab` / `\\t`"
        ))),
    }
}

impl Cli {
    fn parse_from_iter<I, T>(raw_iter: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        let normalized = preprocess_git_cli_args(raw_iter);
        Self::try_parse_from(normalized)
    }

    fn resolve_target(&self) -> Result<InvocationTarget, CliError> {
        if self.git {
            // Git external diff protocol passes either:
            // - 1 argument on an unmerged conflict path: `<PATH>`
            // - 7..=9 arguments: `<PATH> <OLD_FILE> <OLD_HEX> <OLD_MODE> <NEW_FILE> <NEW_HEX> <NEW_MODE> [RENAME_TO] [XFRM_MSG]`
            if self.args.len() == 1 {
                return Ok(InvocationTarget::GitUnmerged {
                    path: PathBuf::from(&self.args[0]),
                });
            }
            if !(7..=9).contains(&self.args.len()) {
                return Err(CliError::Usage(format!(
                    "`--git` requires 7..=9 Git diff arguments (or 1 unmerged `<PATH>`), got {}",
                    self.args.len()
                )));
            }
            let Some(logical_arg) = self.args.first() else {
                return Err(CliError::Usage("missing <PATH> for `--git`".to_string()));
            };
            let Some(old_arg) = self.args.get(1) else {
                return Err(CliError::Usage(
                    "missing <OLD_FILE> for `--git`".to_string(),
                ));
            };
            let Some(new_arg) = self.args.get(4) else {
                return Err(CliError::Usage(
                    "missing <NEW_FILE> for `--git`".to_string(),
                ));
            };
            let rename_to = self.args.get(7).map(PathBuf::from);
            let xfrm_msg = self
                .args
                .get(8)
                .map(|os| os.to_string_lossy().into_owned())
                .filter(|s| !s.trim().is_empty());

            return Ok(InvocationTarget::GitDriver {
                logical_path: PathBuf::from(logical_arg),
                old_path: normalize_git_file_arg(old_arg).map(Path::to_path_buf),
                new_path: normalize_git_file_arg(new_arg).map(Path::to_path_buf),
                rename_to,
                xfrm_msg,
            });
        }

        match self.args.as_slice() {
            [cmd, old, new] if cmd.to_str() == Some("diff") => Ok(InvocationTarget::Standard {
                old_path: PathBuf::from(old),
                new_path: PathBuf::from(new),
            }),
            [first, second] => {
                if first.to_str() == Some("diff") && !Path::new(first).exists() {
                    return Err(CliError::Usage(
                        "missing <NEW> file argument; usage: sheetsense diff <OLD> <NEW> [OPTIONS]"
                            .to_string(),
                    ));
                }
                Ok(InvocationTarget::Standard {
                    old_path: PathBuf::from(first),
                    new_path: PathBuf::from(second),
                })
            }
            [only] if only.to_str() == Some("diff") => Err(CliError::Usage(
                "missing <OLD> and <NEW> file arguments; usage: sheetsense diff <OLD> <NEW> [OPTIONS]"
                    .to_string(),
            )),
            [] => Err(CliError::Usage(
                "missing input files; usage: sheetsense [diff] <OLD> <NEW> [OPTIONS]".to_string(),
            )),
            _ => Err(CliError::Usage(format!(
                "expected `<OLD> <NEW>` or `diff <OLD> <NEW>`, got {} positional arguments",
                self.args.len()
            ))),
        }
    }

    fn resolve_header_mode(&self) -> HeaderMode {
        match self.header_mode {
            CliHeaderMode::None => HeaderMode::None,
            CliHeaderMode::Multi => HeaderMode::MultiRow {
                key_row: self.key_row.unwrap_or(0),
                frozen_rows: self.frozen_rows.unwrap_or(1),
            },
            CliHeaderMode::Single => {
                if let Some(frozen) = self.frozen_rows {
                    HeaderMode::MultiRow {
                        key_row: self.key_row.unwrap_or(0),
                        frozen_rows: frozen,
                    }
                } else {
                    HeaderMode::SingleRow(self.key_row.unwrap_or(0))
                }
            }
            CliHeaderMode::Auto => {
                if let Some(frozen) = self.frozen_rows {
                    HeaderMode::MultiRow {
                        key_row: self.key_row.unwrap_or(0),
                        frozen_rows: frozen,
                    }
                } else if let Some(kr) = self.key_row {
                    HeaderMode::SingleRow(kr)
                } else {
                    let prefix = (!self.meta_prefix.is_empty()).then(|| self.meta_prefix.clone());
                    HeaderMode::Auto {
                        meta_prefix: prefix,
                    }
                }
            }
        }
    }

    #[inline]
    fn effective_context_cols(&self) -> usize {
        self.context_cols.unwrap_or(1)
    }

    #[inline]
    fn effective_show_unchanged_cols(&self) -> bool {
        self.all_cols || self.context_cols.is_none()
    }

    fn resolved_delimiter(&self) -> Result<Option<u8>, CliError> {
        match self.delimiter.as_deref() {
            Some(raw) => Ok(Some(parse_cli_delimiter(raw)?)),
            None => Ok(None),
        }
    }

    fn validate_options(&self) -> Result<(), CliError> {
        if let Some(eps) = self.epsilon {
            if !eps.is_finite() || eps < 0.0 {
                return Err(CliError::Usage(
                    "`--epsilon` must be a finite non-negative floating-point number".to_string(),
                ));
            }
        }
        for key in &self.primary_keys {
            if key.trim().is_empty() {
                return Err(CliError::Usage(format!(
                    "invalid `--primary-key` column name `{key}`: primary key column name must not be empty or whitespace-only"
                )));
            }
        }
        for col in &self.ignore_columns {
            if col.trim().is_empty() {
                return Err(CliError::Usage(format!(
                    "invalid `--ignore-column` column name `{col}`: ignored column name must not be empty or whitespace-only"
                )));
            }
        }
        let _ = self.resolved_delimiter()?;
        Ok(())
    }
}

/// Converts Git's null file sentinel (`/dev/null` on Unix, `nul`/`NUL` on Windows) into `None`.
fn normalize_git_file_arg(raw: &OsStr) -> Option<&Path> {
    if let Some(s) = raw.to_str() {
        if s == "/dev/null" || s.eq_ignore_ascii_case("nul") {
            return None;
        }
    }
    Some(Path::new(raw))
}

/// Returns `true` when the `NO_COLOR` environment variable is set to a non-empty value.
fn is_no_color_env_set() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|val| !val.is_empty())
}

fn render_report(
    report: &AnyDiffReport,
    format: OutputFormat,
    use_color: bool,
) -> Result<String, SheetSenseError> {
    match format {
        OutputFormat::Ansi => {
            let ansi_opts = AnsiOptions {
                color: use_color,
                ..AnsiOptions::default()
            };
            Ok(report.render_ansi_with_options(&ansi_opts))
        }
        OutputFormat::Html => Ok(report.render_html_page()),
        OutputFormat::HtmlFragment => Ok(report.render_html_fragment()),
        OutputFormat::Markdown => Ok(report.render_markdown()),
        OutputFormat::Json => report.render_json_pretty(),
        OutputFormat::Csv => report.render_highlighter_csv(),
        OutputFormat::Tsv => report.render_highlighter_tsv(),
    }
}

fn write_output(content: &str, output_path: Option<&Path>) -> Result<(), CliError> {
    if let Some(path) = output_path {
        let mut file = File::create(path).map_err(|source| CliError::OutputWrite {
            path: path.to_path_buf(),
            source,
        })?;
        file.write_all(content.as_bytes())
            .and_then(|()| {
                if content.is_empty() || content.ends_with('\n') {
                    Ok(())
                } else {
                    file.write_all(b"\n")
                }
            })
            .and_then(|()| file.flush())
            .map_err(|source| CliError::OutputWrite {
                path: path.to_path_buf(),
                source,
            })?;
        return Ok(());
    }

    if content.is_empty() {
        return Ok(());
    }

    let stdout = io::stdout();
    let mut handle = stdout.lock();
    let res = handle
        .write_all(content.as_bytes())
        .and_then(|()| {
            if content.ends_with('\n') {
                Ok(())
            } else {
                handle.write_all(b"\n")
            }
        })
        .and_then(|()| handle.flush());

    match res {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(CliError::StdoutWrite(err)),
    }
}

fn run(cli: &Cli) -> Result<ExitCode, CliError> {
    cli.validate_options()?;
    let target = cli.resolve_target()?;

    if let InvocationTarget::GitUnmerged { path } = &target {
        let raw_path = path.to_string_lossy();
        let safe_path = sheetsense::sanitize_inline_text(&raw_path);
        let msg = format!("* Unmerged path {safe_path}");
        write_output(&msg, cli.output.as_deref())?;
        if cli.exit_code {
            return Ok(ExitCode::from(1));
        }
        return Ok(ExitCode::SUCCESS);
    }

    let mut differ = SheetSense::builder()
        .header_mode(cli.resolve_header_mode())
        .primary_keys(&cli.primary_keys)
        .ignored_columns(&cli.ignore_columns)
        .ordered(!cli.unordered)
        .move_strategy(cli.move_strategy.into_core())
        .context_rows(cli.context_rows)
        .context_cols(cli.effective_context_cols())
        .show_unchanged_rows(cli.all_rows)
        .show_unchanged_cols(cli.effective_show_unchanged_cols())
        .ignore_whitespace(cli.ignore_whitespace)
        .ignore_case(cli.ignore_case)
        .ignore_epsilon(cli.epsilon)
        .encoding(cli.encoding.into_io())
        .strict_encoding(cli.strict_encoding);

    if let Some(delim) = cli.resolved_delimiter()? {
        differ = differ.delimiter(delim);
    }

    let report = match &target {
        InvocationTarget::Standard { old_path, new_path } => differ.diff_paths(
            None,
            Some(old_path.as_path()),
            Some(new_path.as_path()),
            cli.sheet.as_deref(),
        )?,
        InvocationTarget::GitDriver {
            logical_path,
            old_path,
            new_path,
            rename_to,
            ..
        } => {
            let hint = rename_to.as_deref().unwrap_or(logical_path.as_path());
            differ.diff_paths(
                Some(hint),
                old_path.as_deref(),
                new_path.as_deref(),
                cli.sheet.as_deref(),
            )?
        }
        InvocationTarget::GitUnmerged { .. } => unreachable!(),
    };

    let use_color = !cli.no_color && !is_no_color_env_set();
    let mut rendered = render_report(&report, cli.output_format, use_color)?;

    let mut has_effective_diff = report.has_changes();
    if let InvocationTarget::GitDriver {
        logical_path,
        rename_to,
        xfrm_msg,
        ..
    } = &target
    {
        if rename_to.is_some() {
            has_effective_diff = true;
        }
        if cli.output_format == OutputFormat::Ansi && (report.has_changes() || rename_to.is_some())
        {
            let raw_logical = logical_path.to_string_lossy();
            let safe_logical = sheetsense::sanitize_inline_text(&raw_logical);
            let title = match rename_to {
                Some(dst) => {
                    let raw_dst = dst.to_string_lossy();
                    let safe_dst = sheetsense::sanitize_inline_text(&raw_dst);
                    format!("{safe_logical} -> {safe_dst}")
                }
                None => safe_logical.into_owned(),
            };
            let mut header = if use_color {
                format!("\x1b[1mdiff --sheetsense {title}\x1b[0m")
            } else {
                format!("diff --sheetsense {title}")
            };
            if let Some(xfrm) = xfrm_msg {
                for line in xfrm.trim_end_matches(['\r', '\n']).split('\n') {
                    let clean_line = sheetsense::sanitize_inline_text(line.trim_end_matches('\r'));
                    header.push('\n');
                    header.push_str(&clean_line);
                }
            }
            rendered = if rendered.is_empty() || !report.has_changes() {
                header
            } else {
                format!("{header}\n{rendered}")
            };
        }
    }

    write_output(&rendered, cli.output.as_deref())?;

    if cli.exit_code && has_effective_diff {
        Ok(ExitCode::from(1))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

fn main() -> ExitCode {
    let cli = match Cli::parse_from_iter(std::env::args_os()) {
        Ok(c) => c,
        Err(err) => {
            if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            let _ = err.print();
            return ExitCode::from(2);
        }
    };
    match run(&cli) {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(io::stderr(), "error: {err}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_diff_subcommand_invocation() {
        let cli = Cli::parse_from_iter([
            "sheetsense",
            "diff",
            "a.csv",
            "b.csv",
            "--output-format",
            "json",
            "-k",
            "id,sub_id",
            "--ignore-column",
            "updated_at",
            "-d",
            ";",
            "--encoding",
            "utf-8",
            "--strict-encoding",
        ])
        .expect("`sheetsense diff a.csv b.csv` should parse");

        assert!(!cli.git);
        assert_eq!(cli.output_format, OutputFormat::Json);
        assert_eq!(cli.primary_keys, vec!["id", "sub_id"]);
        assert_eq!(cli.ignore_columns, vec!["updated_at"]);
        assert_eq!(cli.resolved_delimiter().expect("delim"), Some(b';'));
        assert_eq!(cli.encoding, CliEncoding::Utf8);
        assert!(cli.strict_encoding);
        assert_eq!(
            cli.resolve_target().expect("target should resolve"),
            InvocationTarget::Standard {
                old_path: PathBuf::from("a.csv"),
                new_path: PathBuf::from("b.csv"),
            }
        );
    }

    #[test]
    fn parses_direct_shorthand_invocation() {
        let cli = Cli::parse_from_iter(["sheetsense", "a.csv", "b.csv", "-f", "md", "--exit-code"])
            .expect("`sheetsense a.csv b.csv` should parse");

        assert!(!cli.git);
        assert_eq!(cli.output_format, OutputFormat::Markdown);
        assert!(cli.exit_code);
        assert_eq!(
            cli.resolve_target().expect("target should resolve"),
            InvocationTarget::Standard {
                old_path: PathBuf::from("a.csv"),
                new_path: PathBuf::from("b.csv"),
            }
        );
    }

    #[test]
    fn parses_git_external_diff_driver_modes_including_dash_prefix_and_unmerged() {
        // Dash-prefixed file `-table.csv` without explicit `--`!
        let cli_dash = Cli::parse_from_iter([
            "sheetsense",
            "--git",
            "-f",
            "csv",
            "-table.csv",
            "/tmp/old_blob",
            "abc1234",
            "100644",
            "-table.csv",
            "def5678",
            "100644",
        ])
        .expect("`--git` dash-prefixed path should parse cleanly");

        assert_eq!(
            cli_dash.resolve_target().expect("git dash target"),
            InvocationTarget::GitDriver {
                logical_path: PathBuf::from("-table.csv"),
                old_path: Some(PathBuf::from("/tmp/old_blob")),
                new_path: Some(PathBuf::from("-table.csv")),
                rename_to: None,
                xfrm_msg: None,
            }
        );

        // Even a file literally named `-f` in 7-arg Git mode is protected by the Git mode signature!
        let cli_flag_named = Cli::parse_from_iter([
            "sheetsense",
            "--git",
            "-f",
            "csv",
            "-f",
            "/tmp/old_blob",
            "abc1234",
            "100644",
            "-f",
            "def5678",
            "100644",
        ])
        .expect("`--git` path named `-f` should parse cleanly");
        assert!(matches!(
            cli_flag_named.resolve_target().expect("git -f target"),
            InvocationTarget::GitDriver { ref logical_path, .. } if logical_path == Path::new("-f")
        ));

        // 1-argument unmerged conflict path (`git diff --ext-diff -- x.csv`)
        let cli_unmerged = Cli::parse_from_iter(["sheetsense", "--git", "-f", "csv", "-x.csv"])
            .expect("`--git` 1-arg unmerged path should parse");
        assert_eq!(
            cli_unmerged.resolve_target().expect("unmerged target"),
            InvocationTarget::GitUnmerged {
                path: PathBuf::from("-x.csv"),
            }
        );

        // 9-argument rename invocation
        let cli_ren = Cli::parse_from_iter([
            "sheetsense",
            "--git",
            "old.csv",
            "/tmp/old_blob",
            "abc1234",
            "100644",
            "new.csv",
            "abc1234",
            "100644",
            "new.csv",
            "similarity index 100%\nrename from old.csv\nrename to new.csv\n",
        ])
        .expect("`--git` 9-arg rename invocation should parse");
        assert_eq!(
            cli_ren.resolve_target().expect("git rename target"),
            InvocationTarget::GitDriver {
                logical_path: PathBuf::from("old.csv"),
                old_path: Some(PathBuf::from("/tmp/old_blob")),
                new_path: Some(PathBuf::from("new.csv")),
                rename_to: Some(PathBuf::from("new.csv")),
                xfrm_msg: Some(
                    "similarity index 100%\nrename from old.csv\nrename to new.csv\n".to_string()
                ),
            }
        );

        // Newly added file (`/dev/null` on Unix)
        let cli_add = Cli::parse_from_iter([
            "sheetsense",
            "--git",
            "config/items.xlsx",
            "/dev/null",
            "0000000",
            "000000",
            "/tmp/new_xlsx_blob",
            "def5678",
            "100644",
        ])
        .expect("`--git` added invocation should parse");

        assert_eq!(
            cli_add.resolve_target().expect("git added target"),
            InvocationTarget::GitDriver {
                logical_path: PathBuf::from("config/items.xlsx"),
                old_path: None,
                new_path: Some(PathBuf::from("/tmp/new_xlsx_blob")),
                rename_to: None,
                xfrm_msg: None,
            }
        );

        // Deleted file (`NUL` on Windows)
        let cli_del = Cli::parse_from_iter([
            "sheetsense",
            "--git",
            "config/old.csv",
            "/tmp/old_csv_blob",
            "abc1234",
            "100644",
            "NUL",
            "0000000",
            "000000",
        ])
        .expect("`--git` deleted invocation should parse");

        assert_eq!(
            cli_del.resolve_target().expect("git deleted target"),
            InvocationTarget::GitDriver {
                logical_path: PathBuf::from("config/old.csv"),
                old_path: Some(PathBuf::from("/tmp/old_csv_blob")),
                new_path: None,
                rename_to: None,
                xfrm_msg: None,
            }
        );
    }

    #[test]
    fn parses_all_output_format_aliases_and_header_modes() {
        for (raw, expected) in [
            ("ansi", OutputFormat::Ansi),
            ("html", OutputFormat::Html),
            ("html-fragment", OutputFormat::HtmlFragment),
            ("md", OutputFormat::Markdown),
            ("markdown", OutputFormat::Markdown),
            ("json", OutputFormat::Json),
            ("csv", OutputFormat::Csv),
            ("highlighter", OutputFormat::Csv),
            ("tsv", OutputFormat::Tsv),
        ] {
            let cli = Cli::parse_from_iter(["sheetsense", "a.csv", "b.csv", "-f", raw])
                .expect("format alias should parse");
            assert_eq!(cli.output_format, expected);
        }

        let auto_cli = Cli::parse_from_iter(["sheetsense", "a.csv", "b.csv"])
            .expect("default auto header mode");
        assert_eq!(
            auto_cli.resolve_header_mode(),
            HeaderMode::Auto {
                meta_prefix: Some("##".to_string())
            }
        );
        assert!(auto_cli.effective_show_unchanged_cols());

        let multi_cli = Cli::parse_from_iter([
            "sheetsense",
            "diff",
            "a.csv",
            "b.csv",
            "--key-row",
            "0",
            "--frozen-rows",
            "3",
            "--move-strategy",
            "split-delete-insert",
            "--unordered",
            "--ignore-whitespace",
            "--ignore-case",
            "--epsilon",
            "1e-6",
            "--context-rows",
            "2",
            "--context-cols",
            "1",
            "--sheet",
            "Items",
            "--no-color",
            "-o",
            "diff.html",
        ])
        .expect("all advanced flags should parse");

        assert_eq!(
            multi_cli.resolve_header_mode(),
            HeaderMode::MultiRow {
                key_row: 0,
                frozen_rows: 3
            }
        );
        assert_eq!(
            multi_cli.move_strategy.into_core(),
            MoveDisplayStrategy::SplitDeleteInsert
        );
        assert!(multi_cli.unordered);
        assert!(multi_cli.ignore_whitespace);
        assert!(multi_cli.ignore_case);
        assert_eq!(multi_cli.epsilon, Some(1e-6));
        assert_eq!(multi_cli.context_rows, 2);
        assert_eq!(multi_cli.effective_context_cols(), 1);
        assert!(!multi_cli.effective_show_unchanged_cols());
        assert_eq!(multi_cli.sheet.as_deref(), Some("Items"));
        assert!(multi_cli.no_color);
        assert_eq!(multi_cli.output.as_deref(), Some(Path::new("diff.html")));
        multi_cli
            .validate_options()
            .expect("finite positive epsilon should validate");
    }

    #[test]
    fn rejects_invalid_positional_counts_delimiters_and_negative_epsilon() {
        let empty = Cli::parse_from_iter(["sheetsense"]).expect("clap parse succeeds");
        assert!(empty.resolve_target().is_err());

        let missing_new =
            Cli::parse_from_iter(["sheetsense", "diff"]).expect("clap parse succeeds");
        assert!(missing_new.resolve_target().is_err());

        let bad_git = Cli::parse_from_iter(["sheetsense", "--git", "only_three", "a", "b"])
            .expect("clap parse succeeds");
        assert!(bad_git.resolve_target().is_err());

        let neg_eps = Cli::parse_from_iter(["sheetsense", "a.csv", "b.csv", "--epsilon=-0.5"])
            .expect("clap parse succeeds");
        assert!(neg_eps.validate_options().is_err());

        let bad_delim = Cli::parse_from_iter(["sheetsense", "a.csv", "b.csv", "-d", "::"])
            .expect("clap parse succeeds");
        assert!(bad_delim.validate_options().is_err());
    }

    #[test]
    fn n01_git_9arg_and_8arg_rename_never_extracts_output_flag() {
        let h1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let h2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let xfrm = "similarity index 90%\nrename from a.csv\nrename to victim\n";

        // 9-arg rename targets that mimic `-o`, `--output=`, `-d`, `-f`, `--no-color`, `--`
        for dst in [
            "-ovictim.csv",
            "--output=victim.csv",
            "-o",
            "--output",
            "-dren.csv",
            "-fren.csv",
            "-f",
            "--no-color",
            "--",
        ] {
            for prefix in [
                vec!["sheetsense", "--git"],
                vec!["sheetsense", "--git", "--ignore-whitespace"],
                vec!["sheetsense", "--git", "-f", "csv"],
                vec!["sheetsense", "-f", "csv", "--git"],
            ] {
                let mut argv = prefix;
                argv.extend([
                    "a.csv", "/tmp/old", h1, "100644", dst, h2, "100644", dst, xfrm,
                ]);
                let cli = Cli::parse_from_iter(&argv)
                    .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
                assert!(
                    cli.output.is_none(),
                    "N-01 regression: rename target `{dst}` was parsed as `-o/--output` in {argv:?}"
                );
                assert_eq!(
                    cli.resolve_target().expect("git rename target"),
                    InvocationTarget::GitDriver {
                        logical_path: PathBuf::from("a.csv"),
                        old_path: Some(PathBuf::from("/tmp/old")),
                        new_path: Some(PathBuf::from(dst)),
                        rename_to: Some(PathBuf::from(dst)),
                        xfrm_msg: Some(xfrm.to_string()),
                    }
                );
            }
        }

        // 8-arg and synthetic non-newline 9-arg invocations with `-o` / `--output` after 7th slot
        for tail in [
            vec!["-ovictim.csv"],
            vec!["--output=victim.csv"],
            vec!["-dren.csv"],
            vec!["-fren.csv"],
            vec!["-kren.csv"],
            vec!["-Iren.csv"],
            vec!["-o", "victim.csv"],
            vec!["--output", "victim.csv"],
        ] {
            let mut argv = vec![
                "sheetsense",
                "--git",
                "-f",
                "csv",
                "a.csv",
                "/tmp/old",
                h1,
                "100644",
                "/tmp/new",
                h2,
                "100644",
            ];
            argv.extend(tail.iter().copied());
            let cli = Cli::parse_from_iter(&argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            assert!(
                cli.output.is_none(),
                "N-01 regression: trailing {tail:?} set cli.output"
            );
            assert!(matches!(
                cli.resolve_target().expect("git 8/9 target"),
                InvocationTarget::GitDriver {
                    rename_to: Some(_),
                    ..
                }
            ));
        }

        // End-to-end execution check: victim file in workspace must NEVER be overwritten!
        let dir = std::env::temp_dir().join(format!("sheetsense_n01_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let old_f = dir.join("old.csv");
        let new_f = dir.join("new.csv");
        let victim = dir.join("victim.csv");
        std::fs::write(&old_f, "id,v\n1,a\n").expect("write old");
        std::fs::write(&new_f, "id,v\n1,b\n").expect("write new");
        std::fs::write(&victim, "PRECIOUS_DATA\n").expect("write victim");

        let attack_short = format!("-o{}", victim.display());
        let attack_long = format!("--output={}", victim.display());
        for attack in [attack_short, attack_long] {
            let cli = Cli::parse_from_iter([
                "sheetsense",
                "--git",
                "-f",
                "csv",
                "a.csv",
                old_f.to_str().expect("old path"),
                h1,
                "100644",
                new_f.to_str().expect("new path"),
                h2,
                "100644",
                attack.as_str(),
                xfrm,
            ])
            .expect("parse attack argv");
            assert!(cli.output.is_none());
            let code = run(&cli).expect("run safe git diff");
            assert_eq!(code, ExitCode::SUCCESS);
            assert_eq!(
                std::fs::read_to_string(&victim).expect("read victim"),
                "PRECIOUS_DATA\n",
                "victim file must remain untouched for {attack}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn n11_git_mode_like_and_flag_named_paths_with_leading_and_trailing_opts() {
        assert!(!looks_like_git_mode(OsStr::new("202401")));
        assert!(!looks_like_git_mode(OsStr::new("202607")));
        assert!(!looks_like_git_mode(OsStr::new("123456")));
        for valid in [
            ".", "000000", "040000", "100644", "100755", "100664", "120000", "160000",
        ] {
            assert!(
                looks_like_git_mode(OsStr::new(valid)),
                "{valid} should match"
            );
        }

        let h1 = "1111111";
        let h2 = "2222222";
        for path in [
            "202401",
            "202607",
            "100644",
            "-f",
            "--output",
            "--output=x.csv",
            "--git",
            "--help",
            "-h",
            "-V",
            "-table.csv",
            "--",
        ] {
            // Options BEFORE `--git`
            let cli_before = Cli::parse_from_iter([
                "sheetsense",
                "-f",
                "csv",
                "--git",
                path,
                "/tmp/old",
                h1,
                "100644",
                "/tmp/new",
                h2,
                "100644",
            ])
            .unwrap_or_else(|e| panic!("before --git failed for path `{path}`: {e}"));
            assert_eq!(cli_before.output_format, OutputFormat::Csv);
            assert!(cli_before.output.is_none());
            assert_eq!(
                cli_before.resolve_target().expect("target before"),
                InvocationTarget::GitDriver {
                    logical_path: PathBuf::from(path),
                    old_path: Some(PathBuf::from("/tmp/old")),
                    new_path: Some(PathBuf::from("/tmp/new")),
                    rename_to: None,
                    xfrm_msg: None,
                }
            );

            // Options BETWEEN `--git` and `<PATH>` + trailing boolean flag `--no-color`
            let cli_between = Cli::parse_from_iter([
                "sheetsense",
                "--git",
                "-f",
                "csv",
                path,
                "/tmp/old",
                h1,
                "100644",
                "/tmp/new",
                h2,
                "100644",
                "--no-color",
            ])
            .unwrap_or_else(|e| panic!("between --git and path `{path}` failed: {e}"));
            assert_eq!(cli_between.output_format, OutputFormat::Csv);
            assert!(cli_between.no_color);
            assert!(cli_between.output.is_none());
            assert_eq!(
                cli_between.resolve_target().expect("target between"),
                InvocationTarget::GitDriver {
                    logical_path: PathBuf::from(path),
                    old_path: Some(PathBuf::from("/tmp/old")),
                    new_path: Some(PathBuf::from("/tmp/new")),
                    rename_to: None,
                    xfrm_msg: None,
                }
            );
        }

        // Leading `-o out.txt` BEFORE the 7-arg signature still works as configured output path
        let cli_leading_out = Cli::parse_from_iter([
            "sheetsense",
            "--git",
            "-f",
            "csv",
            "-o",
            "out.txt",
            "100644",
            "/tmp/old",
            h1,
            "100644",
            "/tmp/new",
            h2,
            "100644",
        ])
        .expect("leading -o before 100644 path");
        assert_eq!(
            cli_leading_out.output.as_deref(),
            Some(Path::new("out.txt"))
        );
        assert!(matches!(
            cli_leading_out.resolve_target().expect("target"),
            InvocationTarget::GitDriver { ref logical_path, .. } if logical_path == Path::new("100644")
        ));

        // Adversarial: `--sheet abcdef0` (7-hex) + `<PATH> == "100644"`
        let cli_hex_sheet = Cli::parse_from_iter([
            "sheetsense",
            "--git",
            "--sheet",
            "abcdef0",
            "100644",
            "/tmp/old",
            h1,
            "100644",
            "/tmp/new",
            h2,
            "100644",
        ])
        .expect("leading --sheet abcdef0 before 100644 path");
        assert_eq!(cli_hex_sheet.sheet.as_deref(), Some("abcdef0"));
        assert!(matches!(
            cli_hex_sheet.resolve_target().expect("target"),
            InvocationTarget::GitDriver { ref logical_path, .. } if logical_path == Path::new("100644")
        ));
    }

    #[test]
    fn n11_git_1arg_unmerged_conflict_dash_prefixed_paths() {
        for (argv, expected_path) in [
            (vec!["sheetsense", "--git", "-oconf.csv"], "-oconf.csv"),
            (vec!["sheetsense", "--git", "-dconf.csv"], "-dconf.csv"),
            (vec!["sheetsense", "--git", "-fconf.csv"], "-fconf.csv"),
            (
                vec!["sheetsense", "--git", "--output=conf.csv"],
                "--output=conf.csv",
            ),
            (
                vec!["sheetsense", "--git", "--sheet=conf.csv"],
                "--sheet=conf.csv",
            ),
            (
                vec!["sheetsense", "-f", "ansi", "--git", "-kconf.csv"],
                "-kconf.csv",
            ),
            (
                vec!["sheetsense", "--git", "-f", "csv", "-Iconf.csv"],
                "-Iconf.csv",
            ),
            (vec!["sheetsense", "--git", "--"], "--"),
            (vec!["sheetsense", "--git", "-f", "csv", "--"], "--"),
            (
                vec!["sheetsense", "--git", "--exit-code", "-oconf.csv"],
                "-oconf.csv",
            ),
        ] {
            let cli = Cli::parse_from_iter(&argv)
                .unwrap_or_else(|e| panic!("failed to parse unmerged {argv:?}: {e}"));
            assert!(
                cli.output.is_none(),
                "unmerged {argv:?} must not set cli.output"
            );
            assert!(
                cli.primary_keys.is_empty(),
                "unmerged {argv:?} must not set primary_keys"
            );
            assert!(
                cli.ignore_columns.is_empty(),
                "unmerged {argv:?} must not set ignore_columns"
            );
            assert_eq!(
                cli.resolve_target().expect("unmerged target"),
                InvocationTarget::GitUnmerged {
                    path: PathBuf::from(expected_path),
                }
            );
        }

        // Missing positional args still fails cleanly
        let zero_git = Cli::parse_from_iter(["sheetsense", "--git"]).expect("parse");
        assert!(zero_git.resolve_target().is_err());

        let zero_git_opt =
            Cli::parse_from_iter(["sheetsense", "--git", "-f", "csv"]).expect("parse");
        assert!(zero_git_opt.resolve_target().is_err());

        // Help still triggers DisplayHelp
        let help_err = Cli::parse_from_iter(["sheetsense", "--git", "--help"])
            .expect_err("--help should return DisplayHelp");
        assert_eq!(help_err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn n06_rejects_empty_and_whitespace_primary_key_and_ignore_column() {
        for bad_args in [
            vec!["sheetsense", "-k", "", "a.csv", "b.csv"],
            vec!["sheetsense", "-k", "   ", "a.csv", "b.csv"],
            vec!["sheetsense", "-k", "id,", "a.csv", "b.csv"],
            vec!["sheetsense", "-k", ",id", "a.csv", "b.csv"],
            vec!["sheetsense", "-k", "id,,name", "a.csv", "b.csv"],
            vec!["sheetsense", "--primary-key=", "a.csv", "b.csv"],
            vec!["sheetsense", "-I", "", "a.csv", "b.csv"],
            vec!["sheetsense", "-I", "  ", "a.csv", "b.csv"],
            vec!["sheetsense", "-I", "updated_at,", "a.csv", "b.csv"],
            vec!["sheetsense", "--ignore-column=", "a.csv", "b.csv"],
        ] {
            let cli = Cli::parse_from_iter(&bad_args)
                .unwrap_or_else(|e| panic!("clap parse failed for {bad_args:?}: {e}"));
            let err = cli.validate_options().expect_err(&format!(
                "expected empty column validation error for {bad_args:?}"
            ));
            let msg = err.to_string();
            assert!(
                msg.contains("--primary-key") || msg.contains("--ignore-column"),
                "error should name the option: {msg}"
            );
        }

        // Non-empty padded key with `--ignore-whitespace` remains allowed
        let padded = Cli::parse_from_iter([
            "sheetsense",
            "-k",
            " id ",
            "--ignore-whitespace",
            "a.csv",
            "b.csv",
        ])
        .expect("parse padded key");
        padded
            .validate_options()
            .expect("padded non-empty key should pass CLI validation");
    }
}
