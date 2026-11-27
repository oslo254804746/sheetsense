#![cfg_attr(test, allow(clippy::unwrap_used))]

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use sheetsense::{
    AnsiOptions, AnyDiffReport, HeaderMode, MoveDisplayStrategy, SheetSense, SheetSenseError,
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
    /// Automatically detect the best header row within the first 5 rows and optional metadata prefix rows.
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

/// Command-line tabular diff tool and Git external diff driver powered by SheetSense.
#[derive(Debug, Parser)]
#[command(
    name = "sheetsense",
    version,
    about = "Intelligent structural diff tool and Git external diff driver for CSV, TSV, and Excel tables",
    override_usage = "sheetsense [OPTIONS] <OLD> <NEW>\n       sheetsense diff [OPTIONS] <OLD> <NEW>\n       sheetsense --git [OPTIONS] <PATH> <OLD_FILE> <OLD_HEX> <OLD_MODE> <NEW_FILE> <NEW_HEX> <NEW_MODE>"
)]
struct Cli {
    /// Invoke as a Git external diff driver (`<PATH> <OLD_FILE> <OLD_HEX> <OLD_MODE> <NEW_FILE> <NEW_HEX> <NEW_MODE>`).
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

    /// Explicit primary key column name(s) (repeatable or comma-separated).
    #[arg(
        short = 'k',
        long = "primary-key",
        value_name = "COL",
        value_delimiter = ','
    )]
    primary_keys: Vec<String>,

    /// Column name(s) to ignore during key indexing and cell comparison (repeatable or comma-separated).
    #[arg(long = "ignore-column", value_name = "COL", value_delimiter = ',')]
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

    /// Treat row order as semantically insignificant (`ordered = false`).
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

    /// Positional arguments (`<OLD> <NEW>`, `diff <OLD> <NEW>`, or 7 Git external diff parameters).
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
    /// Git external diff driver invocation (`sheetsense --git <PATH> <OLD_FILE> ...`).
    GitDriver {
        logical_path: PathBuf,
        old_path: Option<PathBuf>,
        new_path: Option<PathBuf>,
    },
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

impl Cli {
    fn resolve_target(&self) -> Result<InvocationTarget, CliError> {
        if self.git {
            // Git external diff protocol passes 7 positional arguments:
            //   <PATH> <OLD_FILE> <OLD_HEX> <OLD_MODE> <NEW_FILE> <NEW_HEX> <NEW_MODE>
            // (and up to 9 arguments when Git appends optional `rename-to` and `xfrm-msg`).
            if !(7..=9).contains(&self.args.len()) {
                return Err(CliError::Usage(format!(
                    "`--git` requires 7 Git diff arguments (<PATH> <OLD_FILE> <OLD_HEX> <OLD_MODE> <NEW_FILE> <NEW_HEX> <NEW_MODE>), got {}",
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

            return Ok(InvocationTarget::GitDriver {
                logical_path: PathBuf::from(logical_arg),
                old_path: normalize_git_file_arg(old_arg).map(Path::to_path_buf),
                new_path: normalize_git_file_arg(new_arg).map(Path::to_path_buf),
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

    fn validate_options(&self) -> Result<(), CliError> {
        if let Some(eps) = self.epsilon {
            if !eps.is_finite() || eps < 0.0 {
                return Err(CliError::Usage(
                    "`--epsilon` must be a finite non-negative floating-point number".to_string(),
                ));
            }
        }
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

fn filter_non_empty(items: &[String]) -> Vec<String> {
    items.iter().filter(|s| !s.is_empty()).cloned().collect()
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

    let differ = SheetSense::builder()
        .header_mode(cli.resolve_header_mode())
        .primary_keys(filter_non_empty(&cli.primary_keys))
        .ignored_columns(filter_non_empty(&cli.ignore_columns))
        .ordered(!cli.unordered)
        .move_strategy(cli.move_strategy.into_core())
        .context_rows(cli.context_rows)
        .context_cols(cli.effective_context_cols())
        .show_unchanged_rows(cli.all_rows)
        .show_unchanged_cols(cli.effective_show_unchanged_cols())
        .ignore_whitespace(cli.ignore_whitespace)
        .ignore_case(cli.ignore_case)
        .ignore_epsilon(cli.epsilon);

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
        } => differ.diff_paths(
            Some(logical_path.as_path()),
            old_path.as_deref(),
            new_path.as_deref(),
            cli.sheet.as_deref(),
        )?,
    };

    let use_color = !cli.no_color && !is_no_color_env_set();
    let mut rendered = render_report(&report, cli.output_format, use_color)?;

    if let InvocationTarget::GitDriver { logical_path, .. } = &target {
        if cli.output_format == OutputFormat::Ansi && report.has_changes() {
            let display_path = logical_path.display();
            let header = if use_color {
                format!("\x1b[1mdiff --sheetsense {display_path}\x1b[0m")
            } else {
                format!("diff --sheetsense {display_path}")
            };
            rendered = if rendered.is_empty() {
                header
            } else {
                format!("{header}\n{rendered}")
            };
        }
    }

    write_output(&rendered, cli.output.as_deref())?;

    if cli.exit_code && report.has_changes() {
        Ok(ExitCode::from(1))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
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
        let cli = Cli::try_parse_from([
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
        ])
        .expect("`sheetsense diff a.csv b.csv` should parse");

        assert!(!cli.git);
        assert_eq!(cli.output_format, OutputFormat::Json);
        assert_eq!(cli.primary_keys, vec!["id", "sub_id"]);
        assert_eq!(cli.ignore_columns, vec!["updated_at"]);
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
        let cli = Cli::try_parse_from(["sheetsense", "a.csv", "b.csv", "-f", "md", "--exit-code"])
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
    fn parses_git_external_diff_driver_modes() {
        // Modified file
        let cli_mod = Cli::try_parse_from([
            "sheetsense",
            "--git",
            "path/to/item.csv",
            "/tmp/old_blob",
            "abc1234",
            "100644",
            "path/to/item.csv",
            "def5678",
            "100644",
        ])
        .expect("`--git` modified invocation should parse");

        assert_eq!(
            cli_mod.resolve_target().expect("git target should resolve"),
            InvocationTarget::GitDriver {
                logical_path: PathBuf::from("path/to/item.csv"),
                old_path: Some(PathBuf::from("/tmp/old_blob")),
                new_path: Some(PathBuf::from("path/to/item.csv")),
            }
        );

        // Newly added file (`/dev/null` on Unix)
        let cli_add = Cli::try_parse_from([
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
            }
        );

        // Deleted file (`NUL` on Windows)
        let cli_del = Cli::try_parse_from([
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
            let cli = Cli::try_parse_from(["sheetsense", "a.csv", "b.csv", "-f", raw])
                .expect("format alias should parse");
            assert_eq!(cli.output_format, expected);
        }

        let auto_cli = Cli::try_parse_from(["sheetsense", "a.csv", "b.csv"])
            .expect("default auto header mode");
        assert_eq!(
            auto_cli.resolve_header_mode(),
            HeaderMode::Auto {
                meta_prefix: Some("##".to_string())
            }
        );
        assert!(auto_cli.effective_show_unchanged_cols());

        let multi_cli = Cli::try_parse_from([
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
    fn rejects_invalid_positional_counts_and_negative_epsilon() {
        let empty = Cli::try_parse_from(["sheetsense"]).expect("clap parse succeeds");
        assert!(empty.resolve_target().is_err());

        let missing_new = Cli::try_parse_from(["sheetsense", "diff"]).expect("clap parse succeeds");
        assert!(missing_new.resolve_target().is_err());

        let bad_git = Cli::try_parse_from(["sheetsense", "--git", "only_three", "a", "b"])
            .expect("clap parse succeeds");
        assert!(bad_git.resolve_target().is_err());

        let neg_eps = Cli::try_parse_from(["sheetsense", "a.csv", "b.csv", "--epsilon=-0.5"])
            .expect("clap parse succeeds");
        assert!(neg_eps.validate_options().is_err());
    }
}
