use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use rust_xlsxwriter::Workbook;
use serde_json::Value;

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sheetsense_cli_{prefix}_{pid}_{seq}"));
        fs::create_dir_all(&dir).expect("should create temporary test directory");
        Self { path: dir }
    }

    fn file_path(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_sheetsense")
}

fn golden_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/golden")
        .join(name)
}

fn run_cli<I, S>(args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    Command::new(bin_path())
        .env_remove("NO_COLOR")
        .args(args)
        .output()
        .expect("should execute sheetsense binary")
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).expect("CLI stdout should be valid UTF-8")
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).expect("CLI stderr should be valid UTF-8")
}

fn extract_table_summary(val: &Value) -> &Value {
    if let Some(summary) = val.get("summary") {
        return summary;
    }
    if let Some(structured) = val.get("structured") {
        if let Some(summary) = structured.get("summary") {
            return summary;
        }
    }
    if let Some(table) = val.get("Table").or_else(|| val.get("table")) {
        if let Some(summary) = table.get("summary") {
            return summary;
        }
    }
    panic!("expected `summary` field inside JSON diff output, got: {val}");
}

fn json_contains_str(val: &Value, target: &str) -> bool {
    match val {
        Value::String(s) => s.contains(target),
        Value::Array(items) => items.iter().any(|v| json_contains_str(v, target)),
        Value::Object(map) => {
            map.keys().any(|k| k.contains(target))
                || map.values().any(|v| json_contains_str(v, target))
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn write_multisheet_workbook(
    path: &Path,
    sword_atk: f64,
    include_extra_item: bool,
    third_sheet_name: &str,
) {
    let mut wb = Workbook::new();

    // Sheet 1: "Items"
    let items = wb.add_worksheet();
    items
        .set_name("Items")
        .expect("should set Items worksheet name");
    items.write_string(0, 0, "id").expect("write header id");
    items.write_string(0, 1, "name").expect("write header name");
    items.write_string(0, 2, "atk").expect("write header atk");

    items.write_number(1, 0, 101.0).expect("write row1 id");
    items.write_string(1, 1, "青锋剑").expect("write row1 name");
    items.write_number(1, 2, sword_atk).expect("write row1 atk");

    items.write_number(2, 0, 102.0).expect("write row2 id");
    items.write_string(2, 1, "玄铁盾").expect("write row2 name");
    items.write_number(2, 2, 180.0).expect("write row2 atk");

    if include_extra_item {
        items.write_number(3, 0, 103.0).expect("write row3 id");
        items
            .write_string(3, 1, "雷霆战戟")
            .expect("write row3 name");
        items.write_number(3, 2, 340.0).expect("write row3 atk");
    }

    // Sheet 2: "Constants" (unchanged between old and new)
    let constants = wb.add_worksheet();
    constants
        .set_name("Constants")
        .expect("should set Constants worksheet name");
    constants.write_string(0, 0, "key").expect("write key");
    constants.write_string(0, 1, "value").expect("write value");
    constants
        .write_string(1, 0, "max_level")
        .expect("write max_level");
    constants.write_number(1, 1, 60.0).expect("write 60");

    // Sheet 3: either "Legacy" (old) or "Bonuses" (new)
    let third = wb.add_worksheet();
    third
        .set_name(third_sheet_name)
        .expect("should set third worksheet name");
    third.write_string(0, 0, "code").expect("write code");
    third.write_string(0, 1, "label").expect("write label");
    third.write_string(1, 0, "B1").expect("write B1");
    third
        .write_string(1, 1, third_sheet_name)
        .expect("write label val");

    let bytes = wb
        .save_to_buffer()
        .expect("should serialize xlsx workbook to buffer");
    fs::write(path, bytes).expect("should write xlsx workbook to disk");
}

#[test]
fn golden_luban_csv_across_all_output_formats_and_color_modes() {
    let old_csv = golden_fixture("luban_items_old.csv");
    let new_csv = golden_fixture("luban_items_new.csv");

    // 1. Default ANSI output (with color escape sequences enabled)
    let ansi_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
    ]);
    assert_eq!(
        ansi_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&ansi_out)
    );
    let ansi_text = stdout_str(&ansi_out);
    assert!(
        ansi_text.contains("\x1b["),
        "default ANSI output should include SGR color codes"
    );
    assert!(ansi_text.contains("玄铁重剑"));
    assert!(ansi_text.contains("雷霆战戟"));
    assert!(
        ansi_text.contains("-->"),
        "collision with `Lv1->Lv2` must dynamically upgrade arrow to `-->`"
    );

    // 2. `--no-color` disables SGR escape sequences
    let no_color_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
        "--no-color",
    ]);
    assert_eq!(no_color_out.status.code(), Some(0));
    let no_color_text = stdout_str(&no_color_out);
    assert!(
        !no_color_text.contains("\x1b["),
        "`--no-color` must strip all ANSI escape codes"
    );
    assert!(no_color_text.contains("260-->295"));

    // 3. `NO_COLOR=1` environment variable also disables SGR escape sequences
    let env_no_color_out = Command::new(bin_path())
        .env("NO_COLOR", "1")
        .args([
            "diff",
            old_csv.to_str().expect("utf8 old_csv"),
            new_csv.to_str().expect("utf8 new_csv"),
        ])
        .output()
        .expect("should execute sheetsense with NO_COLOR=1");
    assert_eq!(env_no_color_out.status.code(), Some(0));
    assert!(
        !stdout_str(&env_no_color_out).contains("\x1b["),
        "non-empty NO_COLOR env var must disable ANSI colors"
    );

    // 4. `--output-format html` (standalone page)
    let html_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
        "--output-format",
        "html",
    ]);
    assert_eq!(html_out.status.code(), Some(0));
    let html_text = stdout_str(&html_out);
    assert!(html_text.contains("<!DOCTYPE html>") || html_text.contains("<!doctype html>"));
    assert!(html_text.contains("sheetsense-diff"));
    assert!(html_text.contains("玄铁重剑"));
    assert!(html_text.contains("雷霆战戟"));

    // 5. `--output-format html-fragment` (embeddable table without <!DOCTYPE>)
    let frag_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
        "-f",
        "html-fragment",
    ]);
    assert_eq!(frag_out.status.code(), Some(0));
    let frag_text = stdout_str(&frag_out);
    assert!(!frag_text.contains("<!DOCTYPE html>"));
    assert!(frag_text.contains("<table class=\"sheetsense-diff\">"));

    // 6. `--output-format md` and `markdown` alias
    let md_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
        "--output-format",
        "md",
    ]);
    assert_eq!(md_out.status.code(), Some(0));
    let md_text = stdout_str(&md_out);
    assert!(md_text.contains('|'));
    assert!(md_text.contains("260 --> 295"));
    assert!(md_text.contains("Lv1->Lv2"));

    let md_alias_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
        "-f",
        "markdown",
    ]);
    assert_eq!(md_alias_out.status.code(), Some(0));
    assert_eq!(stdout_str(&md_alias_out), md_text);

    // 7. `--output-format json` parsed and validated via `serde_json::Value`
    let json_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
        "--output-format",
        "json",
    ]);
    assert_eq!(json_out.status.code(), Some(0));
    let parsed_json: Value =
        serde_json::from_str(&stdout_str(&json_out)).expect("CLI JSON output must parse cleanly");
    let summary = extract_table_summary(&parsed_json);
    assert_eq!(
        summary.get("header_rows").and_then(Value::as_u64),
        Some(3),
        "Luban ##var/##type/##desc must freeze 3 header rows"
    );
    assert_eq!(
        summary.get("modified_rows").and_then(Value::as_u64),
        Some(2)
    );
    assert_eq!(
        summary.get("inserted_rows").and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        summary.get("unchanged_rows").and_then(Value::as_u64),
        Some(2)
    );
    assert_eq!(summary.get("deleted_rows").and_then(Value::as_u64), Some(0));

    // 8. `--output-format csv` (and `highlighter` alias) + `tsv`
    let csv_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
        "--output-format",
        "csv",
    ]);
    assert_eq!(csv_out.status.code(), Some(0));
    let csv_text = stdout_str(&csv_out);
    assert!(
        csv_text.contains("260-->295"),
        "Highlighter CSV must upgrade arrow to `-->`: {csv_text}"
    );
    assert!(csv_text.contains("附带灼烧持续伤害-->附带强化灼烧持续伤害"));
    assert!(
        csv_text.contains("Lv1->Lv2"),
        "Unchanged `Lv1->Lv2` cell must remain intact"
    );
    assert!(csv_text.contains("+++"));

    let hl_alias_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
        "-f",
        "highlighter",
    ]);
    assert_eq!(hl_alias_out.status.code(), Some(0));
    assert_eq!(stdout_str(&hl_alias_out), csv_text);

    let tsv_out = run_cli([
        "diff",
        old_csv.to_str().expect("utf8 old_csv"),
        new_csv.to_str().expect("utf8 new_csv"),
        "-f",
        "tsv",
    ]);
    assert_eq!(tsv_out.status.code(), Some(0));
    let tsv_text = stdout_str(&tsv_out);
    assert!(tsv_text.contains('\t'));
    assert!(tsv_text.contains("260-->295"));
}

#[test]
fn golden_duplicate_headers_and_row_moves_shorthand_and_output_file() {
    // 1. Direct shorthand (`sheetsense <OLD> <NEW>`) on duplicate & empty headers fixture
    let dup_old = golden_fixture("dup_headers_old.csv");
    let dup_new = golden_fixture("dup_headers_new.csv");

    let dup_out = run_cli([
        dup_old.to_str().expect("utf8 dup_old"),
        dup_new.to_str().expect("utf8 dup_new"),
        "-f",
        "json",
    ]);
    assert_eq!(
        dup_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&dup_out)
    );
    let dup_json: Value =
        serde_json::from_str(&stdout_str(&dup_out)).expect("dup_headers JSON must parse");
    let dup_summary = extract_table_summary(&dup_json);
    assert_eq!(
        dup_summary.get("unchanged_cols").and_then(Value::as_u64),
        Some(6),
        "all 6 columns including duplicate `tag,tag` and empty `,,` must pair cleanly"
    );
    assert_eq!(
        dup_summary.get("inserted_cols").and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        dup_summary.get("deleted_cols").and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        dup_summary.get("modified_rows").and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        dup_summary.get("modified_cells").and_then(Value::as_u64),
        Some(3)
    );

    // 2. Row moves + deletion fixture with Stationary-Barrier ordering and `-o <FILE>`
    let moves_old = golden_fixture("row_moves_old.csv");
    let moves_new = golden_fixture("row_moves_new.csv");
    let temp = TempTestDir::new("moves_out");
    let out_file = temp.file_path("moves_diff.csv");

    let moves_out = run_cli([
        "diff",
        moves_old.to_str().expect("utf8 moves_old"),
        moves_new.to_str().expect("utf8 moves_new"),
        "--all-rows",
        "-f",
        "csv",
        "-o",
        out_file.to_str().expect("utf8 out_file"),
    ]);
    assert_eq!(moves_out.status.code(), Some(0));
    assert!(
        stdout_str(&moves_out).is_empty(),
        "`-o <FILE>` should write output to file rather than stdout"
    );

    let written_csv = fs::read_to_string(&out_file).expect("should read written output file");
    let pos_s1 = written_csv.find("s1,gateway").expect("s1 present");
    let pos_s7 = written_csv
        .find("\n->,s7,analytics,team-bi,8086->9086")
        .or_else(|| written_csv.find("\n:->,s7,analytics,team-bi,8086->9086"))
        .expect("moved+modified s7 present");
    let pos_s2 = written_csv.find("s2,auth").expect("s2 present");
    let pos_s3 = written_csv.find("s3,users").expect("s3 present");
    let pos_s4 = written_csv
        .find("---,s4,billing,team-fin,8083")
        .expect("deleted s4 present");
    let pos_s5 = written_csv.find("s5,search").expect("s5 present");

    assert!(
        pos_s1 < pos_s7
            && pos_s7 < pos_s2
            && pos_s2 < pos_s3
            && pos_s3 < pos_s4
            && pos_s4 < pos_s5,
        "Stationary-Barrier merge must keep deleted `s4` between `s3` and `s5` despite `s7` moving above `s2`:\n{written_csv}"
    );
}

#[test]
fn golden_multisheet_xlsx_diff_and_sheet_filter() {
    let temp = TempTestDir::new("xlsx");
    let old_xlsx = temp.file_path("old_config.xlsx");
    let new_xlsx = temp.file_path("new_config.xlsx");

    write_multisheet_workbook(&old_xlsx, 120.0, false, "Legacy");
    write_multisheet_workbook(&new_xlsx, 155.0, true, "Bonuses");

    // 1. Full multi-sheet workbook diff as JSON
    let wb_json_out = run_cli([
        "diff",
        old_xlsx.to_str().expect("utf8 old_xlsx"),
        new_xlsx.to_str().expect("utf8 new_xlsx"),
        "-f",
        "json",
    ]);
    assert_eq!(
        wb_json_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&wb_json_out)
    );
    let wb_val: Value =
        serde_json::from_str(&stdout_str(&wb_json_out)).expect("workbook JSON must parse");
    assert!(json_contains_str(&wb_val, "Items"));
    assert!(json_contains_str(&wb_val, "155"));
    assert!(json_contains_str(&wb_val, "雷霆战戟"));

    // 2. `--sheet Items` filters only the `Items` worksheet
    let items_csv_out = run_cli([
        "diff",
        old_xlsx.to_str().expect("utf8 old_xlsx"),
        new_xlsx.to_str().expect("utf8 new_xlsx"),
        "--sheet",
        "Items",
        "-f",
        "csv",
    ]);
    assert_eq!(items_csv_out.status.code(), Some(0));
    let items_csv = stdout_str(&items_csv_out);
    assert!(items_csv.contains("120->155"));
    assert!(items_csv.contains("雷霆战戟"));
    assert!(!items_csv.contains("Bonuses"));
    assert!(!items_csv.contains("Legacy"));

    // 3. `--sheet Constants --exit-code` returns 0 because `Constants` is unchanged,
    //    whereas full workbook `--exit-code` returns 1!
    let const_out = run_cli([
        "diff",
        old_xlsx.to_str().expect("utf8 old_xlsx"),
        new_xlsx.to_str().expect("utf8 new_xlsx"),
        "--sheet",
        "Constants",
        "--exit-code",
    ]);
    assert_eq!(
        const_out.status.code(),
        Some(0),
        "unchanged sheet `Constants` must exit with 0 under `--exit-code`"
    );

    let full_exit_out = run_cli([
        "diff",
        old_xlsx.to_str().expect("utf8 old_xlsx"),
        new_xlsx.to_str().expect("utf8 new_xlsx"),
        "--exit-code",
        "--no-color",
    ]);
    assert_eq!(
        full_exit_out.status.code(),
        Some(1),
        "changed workbook must exit with 1 under `--exit-code`"
    );
}

#[test]
fn golden_git_external_diff_driver_modified_added_deleted() {
    let temp = TempTestDir::new("git_driver");

    // Copy fixtures into extensionless temp files to mimic Git's `/tmp/.diff_xxxxxx` staging blobs
    let blob_luban_old = temp.file_path("git_blob_old_a1b2c3");
    let blob_luban_new = temp.file_path("git_blob_new_d4e5f6");
    fs::copy(golden_fixture("luban_items_old.csv"), &blob_luban_old)
        .expect("copy luban_items_old to extensionless blob");
    fs::copy(golden_fixture("luban_items_new.csv"), &blob_luban_new)
        .expect("copy luban_items_new to extensionless blob");

    let blob_xlsx_new = temp.file_path("git_blob_xlsx_998877");
    write_multisheet_workbook(&blob_xlsx_new, 200.0, true, "Bonuses");

    let blob_moves_old = temp.file_path("git_blob_moves_112233");
    fs::copy(golden_fixture("row_moves_old.csv"), &blob_moves_old)
        .expect("copy row_moves_old to extensionless blob");

    // 1. Modified `.csv` via `--git` (must exit 0!)
    let mod_out = run_cli([
        "--git",
        "gamedata/luban_items.csv",
        blob_luban_old.to_str().expect("utf8 blob_luban_old"),
        "1111111",
        "100644",
        blob_luban_new.to_str().expect("utf8 blob_luban_new"),
        "2222222",
        "100644",
        "--no-color",
    ]);
    assert_eq!(
        mod_out.status.code(),
        Some(0),
        "git external diff driver must exit 0 on modified CSV; stderr: {}",
        stderr_str(&mod_out)
    );
    let mod_text = stdout_str(&mod_out);
    assert!(mod_text.contains("gamedata/luban_items.csv"));
    assert!(mod_text.contains("260-->295"));
    assert!(mod_text.contains("雷霆战戟"));

    // 2. Newly added `.xlsx` via `--git` (`/dev/null` as `<old-file>`, extensionless `<new-file>`)
    let add_xlsx_out = run_cli([
        "--git",
        "gamedata/equipment.xlsx",
        "/dev/null",
        "0000000",
        "000000",
        blob_xlsx_new.to_str().expect("utf8 blob_xlsx_new"),
        "3333333",
        "100644",
        "--no-color",
    ]);
    assert_eq!(
        add_xlsx_out.status.code(),
        Some(0),
        "git external diff driver must exit 0 on newly added XLSX; stderr: {}",
        stderr_str(&add_xlsx_out)
    );
    let add_xlsx_text = stdout_str(&add_xlsx_out);
    assert!(add_xlsx_text.contains("gamedata/equipment.xlsx"));
    assert!(add_xlsx_text.contains("青锋剑"));
    assert!(add_xlsx_text.contains("雷霆战戟"));

    // 3. Deleted `.csv` via `--git` (`/dev/null` as `<new-file>`)
    let del_csv_out = run_cli([
        "--git",
        "services/row_moves.csv",
        blob_moves_old.to_str().expect("utf8 blob_moves_old"),
        "4444444",
        "100644",
        "/dev/null",
        "0000000",
        "000000",
        "-f",
        "csv",
    ]);
    assert_eq!(
        del_csv_out.status.code(),
        Some(0),
        "git external diff driver must exit 0 on deleted CSV; stderr: {}",
        stderr_str(&del_csv_out)
    );
    let del_csv_text = stdout_str(&del_csv_out);
    assert!(del_csv_text.contains("---,s1,gateway,team-edge,8080"));
    assert!(del_csv_text.contains("---,s7,analytics,team-bi,8086"));
}

#[test]
fn golden_exit_code_semantics_and_error_reporting() {
    let luban_old = golden_fixture("luban_items_old.csv");
    let luban_new = golden_fixture("luban_items_new.csv");

    // 1. Identical files with `--exit-code` -> status `0`
    let identical_exit = run_cli([
        "diff",
        luban_old.to_str().expect("utf8 luban_old"),
        luban_old.to_str().expect("utf8 luban_old"),
        "--exit-code",
    ]);
    assert_eq!(identical_exit.status.code(), Some(0));

    // 2. Modified files with `--exit-code` -> status `1`
    let changed_exit = run_cli([
        "diff",
        luban_old.to_str().expect("utf8 luban_old"),
        luban_new.to_str().expect("utf8 luban_new"),
        "--exit-code",
        "--no-color",
    ]);
    assert_eq!(changed_exit.status.code(), Some(1));
    assert!(stdout_str(&changed_exit).contains("260-->295"));

    // 3. Modified files WITHOUT `--exit-code` -> status `0`
    let changed_no_exit_flag = run_cli([
        "diff",
        luban_old.to_str().expect("utf8 luban_old"),
        luban_new.to_str().expect("utf8 luban_new"),
        "--no-color",
    ]);
    assert_eq!(changed_no_exit_flag.status.code(), Some(0));

    // 4. Missing file -> status `2` and error message on stderr
    let missing_out = run_cli([
        "diff",
        "non_existent_old_file_12345.csv",
        luban_new.to_str().expect("utf8 luban_new"),
    ]);
    assert_eq!(missing_out.status.code(), Some(2));
    assert!(stderr_str(&missing_out).contains("error:"));
}
