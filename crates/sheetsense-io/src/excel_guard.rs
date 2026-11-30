//! Pre-open container and metadata resource guards for Excel (`.xlsx`, `.xlsm`, `.xlam`, `.xlsb`,
//! `.xls`) and OpenDocument (`.ods`) workbooks.
//!
//! These checks execute **before** delegating to `calamine::open_workbook_auto*`, preventing
//! upstream eager allocations (such as `Xlsx::read_shared_strings` `Vec::reserve(uniqueCount)`,
//! huge `sharedStrings.xml`, `.xls` BIFF8 `DIMENSIONS` / multi-sheet `Range<Data>` expansion,
//! and `.ods` `table:number-rows/columns-repeated` or `<text:s text:c>` bombs) from triggering
//! uncatchable OOM aborts (`handle_alloc_error`) or multi-gigabyte RSS spikes.

use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::mem::size_of;

use calamine::{Cell, Data};
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::QName;
use quick_xml::{Reader as XmlReader, XmlVersion};
use rustc_hash::{FxHashMap, FxHashSet};
use zip::ZipArchive;

use crate::error::IoError;
use crate::excel_io::{ExcelReadOptions, DEFAULT_MAX_WORKBOOK_CELLS};

const OLE2_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const CFB_RESERVED_SECTORS: u32 = 0xFFFF_FFFA;
const CFB_DIFSECT: u32 = 0xFFFF_FFFC;
const CFB_ENDOFCHAIN: u32 = 0xFFFF_FFFE;

const ODS_MAX_ROWS: usize = 1_048_576;
const ODS_MAX_COLUMNS: usize = 16_384;
const ODS_CALAMINE_MAX_CELLS: usize = 100_000_000;

/// Exact byte footprint of `sheetsense_core::DenseTable`'s internal `DenseArena`:
/// `(cells + 1) * size_of::<usize>() + cells * size_of::<u32>() + utf8_bytes` (or `0` when `cells == 0`).
#[inline]
pub(crate) fn dense_arena_bytes(cells: usize, utf8_bytes: usize) -> Option<usize> {
    if cells == 0 {
        return Some(0);
    }
    let offsets_bytes = cells.checked_add(1)?.checked_mul(size_of::<usize>())?;
    let lens_bytes = cells.checked_mul(size_of::<u32>())?;
    offsets_bytes
        .checked_add(lens_bytes)?
        .checked_add(utf8_bytes)
}

/// Reader wrapper that enforces a hard upper bound on decompressed bytes read from a ZIP entry,
/// stopping decompression immediately even if the ZIP central directory forged a smaller `size()`.
struct BoundedReader<R> {
    inner: R,
    read_bytes: u64,
    limit: u64,
    exceeded: bool,
}

impl<R: Read> BoundedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            read_bytes: 0,
            limit,
            exceeded: false,
        }
    }

    fn is_exceeded(&self) -> bool {
        self.exceeded
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.exceeded {
            return Err(io::Error::other("stream resource limit exceeded"));
        }
        let remaining = self.limit.saturating_sub(self.read_bytes);
        if remaining == 0 {
            let mut probe = [0u8; 1];
            match self.inner.read(&mut probe) {
                Ok(0) => return Ok(0),
                Ok(_) => {
                    self.exceeded = true;
                    return Err(io::Error::other("stream resource limit exceeded"));
                }
                Err(e) => return Err(e),
            }
        }
        let max_to_read = (buf.len() as u64).min(remaining) as usize;
        let n = self.inner.read(&mut buf[..max_to_read])?;
        self.read_bytes = self.read_bytes.saturating_add(n as u64);
        Ok(n)
    }
}

/// Inspects an Excel or OpenDocument stream BEFORE passing it to `calamine`.
///
/// - `sheet_name = None` checks workbook-wide limits.
/// - `sheet_name = Some(name)` scopes logical sheet/workbook cell limits to `name` while still
///   enforcing safety bounds on container structures that `calamine` eagerly loads at open time
///   (such as XLSX `sharedStrings.xml`, `.xls` all-sheet `Xls::parse_workbook`, and `.ods`
///   all-table `Ods::new`).
pub(crate) fn precheck_excel_stream<RS: Read + Seek>(
    reader: &mut RS,
    sheet_name: Option<&str>,
    options: &ExcelReadOptions,
) -> Result<(), IoError> {
    let start_pos = reader.stream_position()?;
    let mut header = [0u8; 8];
    let n = read_prefix(reader, &mut header)?;
    reader.seek(SeekFrom::Start(start_pos))?;

    if n >= 8 && header == OLE2_MAGIC {
        let res = precheck_ole2_xls(reader, sheet_name, options);
        let _ = reader.seek(SeekFrom::Start(start_pos));
        return res;
    }

    if n >= 4
        && (header[..4] == *b"PK\x03\x04"
            || header[..4] == *b"PK\x05\x06"
            || header[..4] == *b"PK\x07\x08")
    {
        let res = precheck_zip_workbook(reader, sheet_name, options);
        let _ = reader.seek(SeekFrom::Start(start_pos));
        return res;
    }

    // Some ZIP files carry a short prepended stub; attempt ZipArchive gracefully and fall back
    // to `calamine` if not a valid ZIP container.
    let res = precheck_zip_workbook(reader, sheet_name, options);
    let _ = reader.seek(SeekFrom::Start(start_pos));
    res
}

fn read_prefix<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let k = reader.read(&mut buf[filled..])?;
        if k == 0 {
            break;
        }
        filled += k;
    }
    Ok(filled)
}

#[inline]
fn normalize_zip_path(raw: &str) -> String {
    raw.trim_start_matches(['/', '\\'])
        .replace('\\', "/")
        .to_ascii_lowercase()
}

fn sst_xml_byte_cap(options: &ExcelReadOptions) -> u64 {
    let scaled = (options.max_bytes as u64)
        .saturating_mul(4)
        .saturating_add(256 * 1024);
    let linear = (options.max_bytes as u64).saturating_add(16 * 1024 * 1024);
    scaled.min(linear)
}

fn meta_xml_byte_cap(options: &ExcelReadOptions) -> u64 {
    (options.max_bytes as u64).saturating_add(16 * 1024 * 1024)
}

fn worksheet_xml_byte_cap(options: &ExcelReadOptions) -> u64 {
    (options.max_bytes as u64)
        .saturating_mul(2)
        .saturating_add(64 * 1024 * 1024)
}

fn precheck_zip_workbook<RS: Read + Seek>(
    reader: &mut RS,
    sheet_name: Option<&str>,
    options: &ExcelReadOptions,
) -> Result<(), IoError> {
    let Ok(mut zip) = ZipArchive::new(reader) else {
        // Malformed/truncated ZIP or non-ZIP format: let `calamine` produce its standard error.
        return Ok(());
    };

    // Map normalized lowercase ZIP path -> all matching archive indices (defends against duplicate
    // entry-name smuggling where an archive contains multiple entries with the same path).
    let mut path_indices: FxHashMap<String, Vec<usize>> = FxHashMap::default();
    let mut has_rels = false;
    let mut has_xlsx_workbook = false;
    let mut has_xlsx_sst = false;
    let mut has_xlsb_markers = false;
    let mut has_ods_content = false;

    for i in 0..zip.len() {
        let Ok(file) = zip.by_index_raw(i) else {
            continue;
        };
        let Ok(raw_name) = file.name() else {
            continue;
        };
        let norm = normalize_zip_path(&raw_name);
        if norm == "_rels/.rels" {
            has_rels = true;
        } else if norm.ends_with("workbook.xml") {
            has_xlsx_workbook = true;
        } else if norm.ends_with("sharedstrings.xml") {
            has_xlsx_sst = true;
        } else if norm == "xl/workbook.bin" || norm == "xl/sharedstrings.bin" {
            has_xlsb_markers = true;
        } else if norm == "content.xml" {
            has_ods_content = true;
        }
        path_indices.entry(norm).or_default().push(i);
    }

    // Check ALL applicable format guards whose marker entries exist in the ZIP (defeats polyglot
    // archives carrying both ODS and XLSX payloads).
    if has_ods_content {
        precheck_ods_zip(&mut zip, &path_indices, sheet_name, options)?;
    }
    if has_rels || has_xlsx_workbook || has_xlsx_sst {
        precheck_xlsx_zip(&mut zip, &path_indices, sheet_name, options)?;
    }
    if has_xlsb_markers {
        precheck_xlsb_zip(&mut zip, &path_indices, options)?;
    }

    Ok(())
}

fn check_zip_entry_declared_size<RS: Read + Seek>(
    zip: &mut ZipArchive<RS>,
    idx: usize,
    context: &str,
    max_uncompressed: u64,
) -> Result<(), IoError> {
    let Ok(entry) = zip.by_index_raw(idx) else {
        return Ok(());
    };
    if entry.size() > max_uncompressed {
        return Err(IoError::ResourceLimitExceeded {
            context: context.to_string(),
            detail: format!(
                "uncompressed archive entry size ({} bytes) exceeds limit ({max_uncompressed} bytes)",
                entry.size()
            ),
        });
    }
    Ok(())
}

fn make_xml_reader<R: Read>(reader: R, limit: u64) -> XmlReader<BufReader<BoundedReader<R>>> {
    let mut xml = XmlReader::from_reader(BufReader::new(BoundedReader::new(reader, limit)));
    let cfg = xml.config_mut();
    cfg.check_end_names = false;
    cfg.trim_text(false);
    cfg.check_comments = false;
    cfg.expand_empty_elements = true;
    xml
}

fn xml_attr_str(
    e: &BytesStart<'_>,
    target_local_or_full: &str,
    match_local: bool,
) -> Option<String> {
    for attr_res in e.attributes() {
        let Ok(attr) = attr_res else {
            continue;
        };
        let key_str = if match_local {
            attr.key.local_name().into_inner()
        } else {
            attr.key.as_ref()
        };
        if key_str == target_local_or_full {
            if let Ok(val) = attr.normalized_value(XmlVersion::Implicit1_0) {
                return Some(val.into_owned());
            }
            return Some(attr.value.into_owned());
        }
    }
    None
}

/// Parses an XML unsigned integer count attribute (`uniqueCount`, `count`, etc.) in the same
/// permissive style as `atoi_simd` (trimming whitespace and optional leading `+`), saturating
/// huge decimal strings to `u128::MAX` so astronomically long digit strings are rejected cleanly.
fn parse_xml_u128_count(raw: &str) -> Option<u128> {
    let s = raw.trim();
    let s = s.strip_prefix('+').unwrap_or(s);
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(s.parse::<u128>().unwrap_or(u128::MAX))
}

fn precheck_xlsx_zip<RS: Read + Seek>(
    zip: &mut ZipArchive<RS>,
    path_indices: &FxHashMap<String, Vec<usize>>,
    sheet_name: Option<&str>,
    options: &ExcelReadOptions,
) -> Result<(), IoError> {
    let meta_cap = meta_xml_byte_cap(options);
    let sst_cap = sst_xml_byte_cap(options);
    let ws_cap = worksheet_xml_byte_cap(options);

    // 1. Resolve `xl_path` and `workbook_name` from `_rels/.rels` (just like `calamine::Xlsx`).
    let mut xl_path = "xl/".to_string();
    let mut workbook_name = "workbook.xml".to_string();
    if let Some(indices) = path_indices.get("_rels/.rels") {
        for &idx in indices {
            check_zip_entry_declared_size(zip, idx, "_rels/.rels", meta_cap)?;
            if let Ok(file) = zip.by_index(idx) {
                let mut xml = make_xml_reader(file, meta_cap);
                let mut buf = Vec::with_capacity(512);
                loop {
                    buf.clear();
                    match xml.read_event_into(&mut buf) {
                        Ok(Event::Start(e)) if e.local_name().as_ref() == "Relationship" => {
                            let rel_type = xml_attr_str(&e, "Type", true);
                            let target = xml_attr_str(&e, "Target", true);
                            if rel_type
                                .as_deref()
                                .is_some_and(|t| t.ends_with("/relationships/officeDocument"))
                            {
                                if let Some(t) = target {
                                    let t_norm = t.replace('\\', "/");
                                    let (dir, name) = match t_norm.rfind('/') {
                                        Some(i) => t_norm.split_at(i + 1),
                                        None => ("", t_norm.as_str()),
                                    };
                                    xl_path = dir.trim_start_matches('/').to_string();
                                    if !name.is_empty() {
                                        workbook_name = name.to_string();
                                    }
                                }
                            }
                        }
                        Ok(Event::Eof) => break,
                        Err(_) => {
                            if xml.get_ref().get_ref().is_exceeded() {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: "_rels/.rels".to_string(),
                                    detail: format!(
                                        "decompressed XML exceeds limit ({meta_cap} bytes)"
                                    ),
                                });
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // 2. Guard `{xl_path}sharedStrings.xml` AND any other `*sharedstrings.xml` entry.
    let expected_sst = normalize_zip_path(&format!("{xl_path}sharedStrings.xml"));
    let mut sst_indices: Vec<(String, usize)> = Vec::new();
    if let Some(indices) = path_indices.get(&expected_sst) {
        for &idx in indices {
            sst_indices.push((expected_sst.clone(), idx));
        }
    }
    for (norm, indices) in path_indices {
        if norm != &expected_sst && norm.ends_with("sharedstrings.xml") {
            for &idx in indices {
                sst_indices.push((norm.clone(), idx));
            }
        }
    }
    for (sst_path, idx) in sst_indices {
        precheck_xlsx_shared_strings(zip, idx, &sst_path, sheet_name, options, sst_cap)?;
    }

    // 3. Guard eagerly loaded metadata XML parts (`styles.xml`, `theme1.xml`, `workbook.xml`, rels).
    let rels_path = normalize_zip_path(&format!("{xl_path}_rels/{workbook_name}.rels"));
    let wb_path = normalize_zip_path(&format!("{xl_path}{workbook_name}"));
    let styles_path = normalize_zip_path(&format!("{xl_path}styles.xml"));
    let theme_path = normalize_zip_path(&format!("{xl_path}theme/theme1.xml"));

    for meta_path in [&styles_path, &theme_path, &rels_path, &wb_path] {
        if let Some(indices) = path_indices.get(meta_path) {
            for &idx in indices {
                check_zip_entry_declared_size(zip, idx, meta_path, meta_cap)?;
            }
        }
    }

    // 4. Parse workbook relationships + workbook sheet list (bounded) so we can check declared
    //    uncompressed sizes of ONLY the in-scope worksheet XMLs without touching unrelated sheets
    //    when single-sheet mode (`--sheet`) is active.
    let mut rel_targets: FxHashMap<String, (String, bool)> = FxHashMap::default();
    if let Some(indices) = path_indices.get(&rels_path) {
        if let Some(&idx) = indices.last() {
            if let Ok(file) = zip.by_index(idx) {
                let mut xml = make_xml_reader(file, meta_cap);
                let mut buf = Vec::with_capacity(512);
                loop {
                    buf.clear();
                    match xml.read_event_into(&mut buf) {
                        Ok(Event::Start(e)) if e.local_name().as_ref() == "Relationship" => {
                            let id = xml_attr_str(&e, "Id", true);
                            let rel_type = xml_attr_str(&e, "Type", true);
                            let target = xml_attr_str(&e, "Target", true);
                            if let (Some(id), Some(target)) = (id, target) {
                                let is_ws = rel_type
                                    .as_deref()
                                    .is_some_and(|t| t.split('/').next_back() == Some("worksheet"));
                                rel_targets.insert(id, (target, is_ws));
                            }
                        }
                        Ok(Event::Eof) => break,
                        Err(_) => {
                            if xml.get_ref().get_ref().is_exceeded() {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: rels_path,
                                    detail: format!(
                                        "decompressed XML exceeds limit ({meta_cap} bytes)"
                                    ),
                                });
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let mut target_sheet_paths: Vec<(String, String)> = Vec::new();
    if let Some(indices) = path_indices.get(&wb_path) {
        if let Some(&idx) = indices.last() {
            if let Ok(file) = zip.by_index(idx) {
                let mut xml = make_xml_reader(file, meta_cap);
                let mut buf = Vec::with_capacity(512);
                loop {
                    buf.clear();
                    match xml.read_event_into(&mut buf) {
                        Ok(Event::Start(e)) if e.local_name().as_ref() == "sheet" => {
                            let name = xml_attr_str(&e, "name", true);
                            let rid = xml_attr_str(&e, "id", true);
                            if let (Some(name), Some(rid)) = (name, rid) {
                                if let Some((target, true)) = rel_targets.get(&rid) {
                                    let in_scope =
                                        sheet_name.is_none() || sheet_name == Some(name.as_str());
                                    if in_scope {
                                        let resolved = if let Some(abs) = target.strip_prefix('/') {
                                            normalize_zip_path(abs)
                                        } else {
                                            normalize_zip_path(&format!("{xl_path}{target}"))
                                        };
                                        target_sheet_paths.push((name, resolved));
                                    }
                                }
                            }
                        }
                        Ok(Event::Eof) => break,
                        Err(_) => {
                            if xml.get_ref().get_ref().is_exceeded() {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: wb_path,
                                    detail: format!(
                                        "decompressed XML exceeds limit ({meta_cap} bytes)"
                                    ),
                                });
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    for (ws_name, ws_path) in target_sheet_paths {
        if let Some(ws_indices) = path_indices.get(&ws_path) {
            for &ws_idx in ws_indices {
                check_zip_entry_declared_size(
                    zip,
                    ws_idx,
                    &format!("worksheet '{ws_name}' ({ws_path})"),
                    ws_cap,
                )?;
            }
        }
    }

    Ok(())
}

fn precheck_xlsx_shared_strings<RS: Read + Seek>(
    zip: &mut ZipArchive<RS>,
    idx: usize,
    sst_path: &str,
    sheet_name: Option<&str>,
    options: &ExcelReadOptions,
    sst_cap: u64,
) -> Result<(), IoError> {
    check_zip_entry_declared_size(zip, idx, sst_path, sst_cap)?;

    let Ok(file) = zip.by_index(idx) else {
        return Ok(());
    };
    let mut xml = make_xml_reader(file, sst_cap);
    let mut buf = Vec::with_capacity(1024);

    let mut seen_sst = false;
    let mut si_count = 0usize;
    let mut sst_text_bytes = 0usize;
    let mut in_si = false;
    let mut in_t = false;
    let mut rph_depth = 0usize;

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                let name = local.as_ref();
                if !seen_sst && name == "sst" {
                    seen_sst = true;

                    if let Some(uc_raw) = xml_attr_str(&e, "uniqueCount", true) {
                        if let Some(uc) = parse_xml_u128_count(&uc_raw) {
                            if uc > options.max_workbook_cells as u128 {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: sst_path.to_string(),
                                    detail: format!(
                                        "sst uniqueCount ({uc}) exceeds max_workbook_cells ({})",
                                        options.max_workbook_cells
                                    ),
                                });
                            }
                            let vec_bytes = uc.saturating_mul(size_of::<String>() as u128);
                            if vec_bytes > options.max_bytes as u128 {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: sst_path.to_string(),
                                    detail: format!(
                                        "sst uniqueCount ({uc}) reservation ({vec_bytes} bytes) exceeds max_bytes ({} bytes)",
                                        options.max_bytes
                                    ),
                                });
                            }
                        }
                    }

                    if let Some(cnt_raw) = xml_attr_str(&e, "count", true) {
                        if let Some(cnt) = parse_xml_u128_count(&cnt_raw) {
                            let count_limit = if sheet_name.is_none() {
                                options.max_workbook_cells as u128
                            } else {
                                options.max_workbook_cells.max(DEFAULT_MAX_WORKBOOK_CELLS) as u128
                            };
                            if cnt > count_limit {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: sst_path.to_string(),
                                    detail: format!(
                                        "sst count ({cnt}) exceeds max_workbook_cells ({count_limit})"
                                    ),
                                });
                            }
                        }
                    }
                } else if name == "si" {
                    in_si = true;
                    in_t = false;
                    rph_depth = 0;
                    si_count =
                        si_count
                            .checked_add(1)
                            .ok_or_else(|| IoError::ResourceLimitExceeded {
                                context: sst_path.to_string(),
                                detail: "shared string item count overflowed usize".to_string(),
                            })?;
                    if si_count > options.max_workbook_cells {
                        return Err(IoError::ResourceLimitExceeded {
                            context: sst_path.to_string(),
                            detail: format!(
                                "shared string count ({si_count}) exceeds max_workbook_cells ({})",
                                options.max_workbook_cells
                            ),
                        });
                    }
                    let vec_bytes = si_count.saturating_mul(size_of::<String>());
                    if vec_bytes > options.max_bytes {
                        return Err(IoError::ResourceLimitExceeded {
                            context: sst_path.to_string(),
                            detail: format!(
                                "shared string table metadata ({vec_bytes} bytes) exceeds max_bytes ({} bytes)",
                                options.max_bytes
                            ),
                        });
                    }
                } else if in_si && name == "rPh" {
                    rph_depth += 1;
                } else if in_si && rph_depth == 0 && name == "t" {
                    in_t = true;
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                let name = local.as_ref();
                if name == "si" {
                    in_si = false;
                    in_t = false;
                    rph_depth = 0;
                } else if name == "rPh" {
                    rph_depth = rph_depth.saturating_sub(1);
                } else if name == "t" {
                    in_t = false;
                } else if name == "sst" {
                    break;
                }
            }
            Ok(Event::Text(t)) if in_si && in_t && rph_depth == 0 => {
                sst_text_bytes = sst_text_bytes.saturating_add(t.len());
                let est = dense_arena_bytes(si_count.max(1), sst_text_bytes);
                if est.is_none_or(|b| b > options.max_bytes) {
                    return Err(IoError::ResourceLimitExceeded {
                        context: sst_path.to_string(),
                        detail: format!(
                            "shared string table text ({sst_text_bytes} bytes across {si_count} entries) exceeds max_bytes ({} bytes)",
                            options.max_bytes
                        ),
                    });
                }
            }
            Ok(Event::CData(c)) if in_si && in_t && rph_depth == 0 => {
                sst_text_bytes = sst_text_bytes.saturating_add(c.len());
                let est = dense_arena_bytes(si_count.max(1), sst_text_bytes);
                if est.is_none_or(|b| b > options.max_bytes) {
                    return Err(IoError::ResourceLimitExceeded {
                        context: sst_path.to_string(),
                        detail: format!(
                            "shared string table text ({sst_text_bytes} bytes across {si_count} entries) exceeds max_bytes ({} bytes)",
                            options.max_bytes
                        ),
                    });
                }
            }
            Ok(Event::GeneralRef(_)) if in_si && in_t && rph_depth == 0 => {
                sst_text_bytes = sst_text_bytes.saturating_add(1);
                let est = dense_arena_bytes(si_count.max(1), sst_text_bytes);
                if est.is_none_or(|b| b > options.max_bytes) {
                    return Err(IoError::ResourceLimitExceeded {
                        context: sst_path.to_string(),
                        detail: format!(
                            "shared string table text exceeds max_bytes ({} bytes)",
                            options.max_bytes
                        ),
                    });
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => {
                if xml.get_ref().get_ref().is_exceeded() {
                    return Err(IoError::ResourceLimitExceeded {
                        context: sst_path.to_string(),
                        detail: format!(
                            "decompressed sharedStrings.xml exceeds limit ({sst_cap} bytes)"
                        ),
                    });
                }
                break;
            }
            _ => {}
        }
    }

    Ok(())
}

fn verify_zip_entry_decompressed_size<RS: Read + Seek>(
    zip: &mut ZipArchive<RS>,
    idx: usize,
    context: &str,
    cap: u64,
) -> Result<(), IoError> {
    check_zip_entry_declared_size(zip, idx, context, cap)?;
    let Ok(file) = zip.by_index(idx) else {
        return Ok(());
    };
    let mut bounded = BoundedReader::new(file, cap);
    let mut scratch = [0u8; 8192];
    loop {
        match bounded.read(&mut scratch) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => {
                if bounded.is_exceeded() {
                    return Err(IoError::ResourceLimitExceeded {
                        context: context.to_string(),
                        detail: format!("decompressed {context} exceeds limit ({cap} bytes)"),
                    });
                }
                break;
            }
        }
    }
    Ok(())
}

fn read_xlsb_u8<R: Read>(r: &mut R) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_xlsb_record_type<R: Read>(r: &mut R) -> io::Result<Option<u16>> {
    let mut first = [0u8; 1];
    match r.read(&mut first) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err(e),
    }
    let b = first[0];
    if (b & 0x80) != 0 {
        let b2 = read_xlsb_u8(r)?;
        Ok(Some((b & 0x7F) as u16 + (((b2 & 0x7F) as u16) << 7)))
    } else {
        Ok(Some(b as u16))
    }
}

fn read_xlsb_record_len<R: Read>(r: &mut R) -> io::Result<usize> {
    let mut b = read_xlsb_u8(r)?;
    let mut len = (b & 0x7F) as usize;
    for i in 1..4 {
        if (b & 0x80) == 0 {
            break;
        }
        b = read_xlsb_u8(r)?;
        len += ((b & 0x7F) as usize) << (7 * i);
    }
    Ok(len)
}

fn precheck_xlsb_shared_strings_bin<RS: Read + Seek>(
    zip: &mut ZipArchive<RS>,
    idx: usize,
    options: &ExcelReadOptions,
    sst_cap: u64,
) -> Result<(), IoError> {
    const CTX: &str = "xl/sharedStrings.bin";
    check_zip_entry_declared_size(zip, idx, CTX, sst_cap)?;
    let Ok(file) = zip.by_index(idx) else {
        return Ok(());
    };

    let mut reader = BufReader::new(BoundedReader::new(file, sst_cap));
    let record_cap = options.max_bytes.max(1024 * 1024);
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut si_count = 0usize;
    let mut sst_text_bytes = 0usize;

    loop {
        let typ = match read_xlsb_record_type(&mut reader) {
            Ok(Some(t)) => t,
            Ok(None) => break,
            Err(_) => {
                if reader.get_ref().is_exceeded() {
                    return Err(IoError::ResourceLimitExceeded {
                        context: CTX.to_string(),
                        detail: format!("decompressed {CTX} exceeds limit ({sst_cap} bytes)"),
                    });
                }
                break;
            }
        };
        let len = match read_xlsb_record_len(&mut reader) {
            Ok(l) => l,
            Err(_) => {
                if reader.get_ref().is_exceeded() {
                    return Err(IoError::ResourceLimitExceeded {
                        context: CTX.to_string(),
                        detail: format!("decompressed {CTX} exceeds limit ({sst_cap} bytes)"),
                    });
                }
                break;
            }
        };
        if len > record_cap {
            return Err(IoError::ResourceLimitExceeded {
                context: CTX.to_string(),
                detail: format!(
                    "XLSB shared string record length ({len} bytes) exceeds limit ({record_cap} bytes)"
                ),
            });
        }
        if buf.len() < len {
            buf.resize(len, 0);
        }
        if reader.read_exact(&mut buf[..len]).is_err() {
            if reader.get_ref().is_exceeded() {
                return Err(IoError::ResourceLimitExceeded {
                    context: CTX.to_string(),
                    detail: format!("decompressed {CTX} exceeds limit ({sst_cap} bytes)"),
                });
            }
            break;
        }

        match typ {
            // BrtBeginSst (0x009F)
            0x009F if len >= 8 => {
                if let Some(unique_cnt) = le_u32(&buf[..len], 4) {
                    let unique = unique_cnt as usize;
                    if unique > options.max_workbook_cells {
                        return Err(IoError::ResourceLimitExceeded {
                            context: CTX.to_string(),
                            detail: format!(
                                "XLSB shared string uniqueCount ({unique}) exceeds max_workbook_cells ({})",
                                options.max_workbook_cells
                            ),
                        });
                    }
                    let vec_bytes = unique.saturating_mul(size_of::<String>());
                    if vec_bytes > options.max_bytes {
                        return Err(IoError::ResourceLimitExceeded {
                            context: CTX.to_string(),
                            detail: format!(
                                "XLSB shared string table metadata ({vec_bytes} bytes) exceeds max_bytes ({} bytes)",
                                options.max_bytes
                            ),
                        });
                    }
                }
            }
            // BrtSSTItem (0x0013)
            0x0013 => {
                si_count =
                    si_count
                        .checked_add(1)
                        .ok_or_else(|| IoError::ResourceLimitExceeded {
                            context: CTX.to_string(),
                            detail: "XLSB shared string count overflowed usize".to_string(),
                        })?;
                if si_count > options.max_workbook_cells {
                    return Err(IoError::ResourceLimitExceeded {
                        context: CTX.to_string(),
                        detail: format!(
                            "XLSB shared string count ({si_count}) exceeds max_workbook_cells ({})",
                            options.max_workbook_cells
                        ),
                    });
                }
                let utf8_add = if len >= 5 {
                    let cch = le_u32(&buf[..len], 1).unwrap_or(0) as usize;
                    let byte_end = 5usize.saturating_add(cch.saturating_mul(2)).min(len);
                    encoding_rs::UTF_16LE.decode(&buf[5..byte_end]).0.len()
                } else {
                    0
                };
                sst_text_bytes = sst_text_bytes.saturating_add(utf8_add);
                let vec_bytes = si_count
                    .saturating_mul(size_of::<String>())
                    .saturating_add(sst_text_bytes);
                let arena_est = dense_arena_bytes(si_count, sst_text_bytes);
                if vec_bytes > options.max_bytes || arena_est.is_none_or(|b| b > options.max_bytes)
                {
                    return Err(IoError::ResourceLimitExceeded {
                        context: CTX.to_string(),
                        detail: format!(
                            "XLSB shared string table ({si_count} entries, {sst_text_bytes} UTF-8 bytes) exceeds max_bytes ({} bytes)",
                            options.max_bytes
                        ),
                    });
                }
            }
            // BrtEndSst (0x00A0)
            0x00A0 => break,
            _ => {}
        }
    }

    Ok(())
}

fn precheck_xlsb_zip<RS: Read + Seek>(
    zip: &mut ZipArchive<RS>,
    path_indices: &FxHashMap<String, Vec<usize>>,
    options: &ExcelReadOptions,
) -> Result<(), IoError> {
    let sst_cap = sst_xml_byte_cap(options);
    let meta_cap = meta_xml_byte_cap(options);

    if let Some(indices) = path_indices.get("xl/sharedstrings.bin") {
        for &idx in indices {
            precheck_xlsb_shared_strings_bin(zip, idx, options, sst_cap)?;
        }
    }
    for part in [
        "xl/styles.bin",
        "xl/workbook.bin",
        "xl/_rels/workbook.bin.rels",
    ] {
        if let Some(indices) = path_indices.get(part) {
            for &idx in indices {
                verify_zip_entry_decompressed_size(zip, idx, part, meta_cap)?;
            }
        }
    }
    Ok(())
}

fn precheck_ods_zip<RS: Read + Seek>(
    zip: &mut ZipArchive<RS>,
    path_indices: &FxHashMap<String, Vec<usize>>,
    sheet_name: Option<&str>,
    options: &ExcelReadOptions,
) -> Result<(), IoError> {
    let meta_cap = meta_xml_byte_cap(options);
    let content_cap = sst_xml_byte_cap(options);

    if let Some(indices) = path_indices.get("meta-inf/manifest.xml") {
        for &idx in indices {
            check_zip_entry_declared_size(zip, idx, "META-INF/manifest.xml", meta_cap)?;
        }
    }

    let Some(content_indices) = path_indices.get("content.xml") else {
        return Ok(());
    };

    for &idx in content_indices {
        precheck_ods_content_xml(zip, idx, sheet_name, options, content_cap)?;
    }

    Ok(())
}

#[allow(clippy::too_many_lines)]
fn precheck_ods_content_xml<RS: Read + Seek>(
    zip: &mut ZipArchive<RS>,
    idx: usize,
    sheet_name: Option<&str>,
    options: &ExcelReadOptions,
    content_cap: u64,
) -> Result<(), IoError> {
    check_zip_entry_declared_size(zip, idx, "content.xml", content_cap)?;

    let Ok(file) = zip.by_index(idx) else {
        return Ok(());
    };
    let mut xml = make_xml_reader(file, content_cap);
    let mut buf = Vec::with_capacity(1024);
    let mut row_buf = Vec::with_capacity(1024);
    let mut cell_buf = Vec::with_capacity(512);

    let mut cum_ods_retained_bytes = 0usize;
    let mut cum_target_cells = 0usize;
    let mut cum_target_dense_bytes = 0usize;
    // Account for `calamine::Ods`'s eager heap usage while avoiding false positives on tiny SDK
    // unit tests whose `max_bytes` is only a few hundred bytes.
    let calamine_byte_cap = options.max_bytes.max(1024 * 1024);

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().as_ref() == "table:table" => {
                let Some(table_name) = xml_attr_str(&e, "table:name", false) else {
                    continue;
                };
                let in_scope = sheet_name.is_none() || sheet_name == Some(table_name.as_str());

                let mut cur_row = 0usize;
                let mut min_val_row: Option<usize> = None;
                let mut max_val_row = 0usize;
                let mut min_val_col = usize::MAX;
                let mut max_val_col = 0usize;
                let mut sheet_val_utf8 = 0usize;

                let mut min_fmla_row: Option<usize> = None;
                let mut max_fmla_row = 0usize;
                let mut min_fmla_col = usize::MAX;
                let mut max_fmla_col = 0usize;
                let mut sheet_fmla_utf8 = 0usize;

                let mut raw_pushed_cells = 0usize;

                loop {
                    row_buf.clear();
                    match xml.read_event_into(&mut row_buf) {
                        Ok(Event::Start(re)) if re.name().as_ref() == "table:table-row" => {
                            let raw_row_repeats =
                                match xml_attr_str(&re, "table:number-rows-repeated", false) {
                                    Some(v) => match v.trim().parse::<usize>() {
                                        Ok(n) => n,
                                        Err(_) => return Ok(()),
                                    },
                                    None => 1,
                                };
                            let remaining_rows = ODS_MAX_ROWS.saturating_sub(cur_row);
                            let capped_row_repeats = raw_row_repeats.min(remaining_rows);

                            let mut cur_col = 0usize;
                            let mut pending_empty_cols = 0usize;
                            let mut row_has_val = false;
                            let mut row_has_fmla = false;
                            let mut row_min_val_col = usize::MAX;
                            let mut row_max_val_col = 0usize;
                            let mut row_min_fmla_col = usize::MAX;
                            let mut row_max_fmla_col = 0usize;
                            let mut row_val_utf8 = 0usize;
                            let mut row_fmla_utf8 = 0usize;

                            loop {
                                cell_buf.clear();
                                match xml.read_event_into(&mut cell_buf) {
                                    Ok(Event::Start(ce))
                                        if ce.name().as_ref() == "table:table-cell"
                                            || ce.name().as_ref() == "table:covered-table-cell" =>
                                    {
                                        let raw_col_repeats = match xml_attr_str(
                                            &ce,
                                            "table:number-columns-repeated",
                                            false,
                                        ) {
                                            Some(v) => match v.trim().parse::<usize>() {
                                                Ok(n) => n,
                                                Err(_) => return Ok(()),
                                            },
                                            None => 1,
                                        };

                                        let mut has_val = false;
                                        let mut is_string_type = false;
                                        let mut is_error_type = false;
                                        let mut cell_val_len = 0usize;
                                        let mut has_fmla = false;
                                        let mut cell_fmla_len = 0usize;

                                        for attr_res in ce.attributes() {
                                            let Ok(attr) = attr_res else {
                                                continue;
                                            };
                                            let key = attr.key.as_ref();
                                            let val_len = attr.value.len();
                                            match key {
                                                "office:value" if !has_val => {
                                                    has_val = true;
                                                    cell_val_len = val_len.max(1);
                                                }
                                                "office:string-value"
                                                | "office:date-value"
                                                | "office:time-value"
                                                    if !has_val =>
                                                {
                                                    has_val = true;
                                                    cell_val_len = val_len;
                                                }
                                                "office:boolean-value" if !has_val => {
                                                    has_val = true;
                                                    cell_val_len = 4;
                                                }
                                                "office:value-type" if !has_val => {
                                                    is_string_type =
                                                        attr.value.as_ref() == "string";
                                                }
                                                "calcext:value-type" => {
                                                    is_error_type = attr.value.as_ref() == "error";
                                                }
                                                "table:formula" => {
                                                    has_fmla = !attr.value.is_empty();
                                                    cell_fmla_len = val_len;
                                                }
                                                _ => {}
                                            }
                                        }

                                        let read_cell_text = (!has_val && is_string_type)
                                            || (is_error_type && cell_val_len == 0);
                                        if read_cell_text {
                                            has_val = true;
                                            let mut text_len = 0usize;
                                            let mut first_p = true;
                                            let mut in_annotation = false;
                                            let mut inner_buf = Vec::with_capacity(256);
                                            loop {
                                                inner_buf.clear();
                                                match xml.read_event_into(&mut inner_buf) {
                                                    Ok(Event::Start(ie)) => {
                                                        let iname = ie.name();
                                                        let istr = iname.as_ref();
                                                        if istr == "office:annotation" {
                                                            in_annotation = true;
                                                        } else if !in_annotation {
                                                            if istr == "text:p" {
                                                                if first_p {
                                                                    first_p = false;
                                                                } else {
                                                                    text_len =
                                                                        text_len.saturating_add(1);
                                                                }
                                                            } else if istr == "text:s" {
                                                                let spaces = xml_attr_str(
                                                                    &ie, "text:c", false,
                                                                )
                                                                .and_then(|s| {
                                                                    s.trim().parse::<usize>().ok()
                                                                })
                                                                .unwrap_or(1);
                                                                text_len =
                                                                    text_len.saturating_add(spaces);
                                                                if text_len > options.max_bytes {
                                                                    return Err(IoError::ResourceLimitExceeded {
                                                                        context: format!("worksheet '{table_name}'"),
                                                                        detail: format!(
                                                                            "ODS text:s repetition ({text_len} bytes) exceeds max_bytes ({} bytes)",
                                                                            options.max_bytes
                                                                        ),
                                                                    });
                                                                }
                                                            } else if istr == "text:tab"
                                                                || istr == "text:line-break"
                                                            {
                                                                text_len =
                                                                    text_len.saturating_add(1);
                                                            }
                                                        }
                                                    }
                                                    Ok(Event::End(ie)) => {
                                                        let iname = ie.name();
                                                        let istr = iname.as_ref();
                                                        if istr == "office:annotation" {
                                                            in_annotation = false;
                                                        } else if istr == "table:table-cell"
                                                            || istr == "table:covered-table-cell"
                                                        {
                                                            break;
                                                        }
                                                    }
                                                    Ok(Event::Text(t)) if !in_annotation => {
                                                        text_len = text_len.saturating_add(t.len());
                                                    }
                                                    Ok(Event::CData(c)) if !in_annotation => {
                                                        text_len = text_len.saturating_add(c.len());
                                                    }
                                                    Ok(Event::GeneralRef(_)) if !in_annotation => {
                                                        text_len = text_len.saturating_add(1);
                                                    }
                                                    Ok(Event::Eof) => break,
                                                    Err(_) => {
                                                        if xml.get_ref().get_ref().is_exceeded() {
                                                            return Err(
                                                                IoError::ResourceLimitExceeded {
                                                                    context: "content.xml"
                                                                        .to_string(),
                                                                    detail: format!(
                                                                        "decompressed ODS content.xml exceeds limit ({content_cap} bytes)"
                                                                    ),
                                                                },
                                                            );
                                                        }
                                                        return Ok(());
                                                    }
                                                    _ => {}
                                                }
                                            }
                                            cell_val_len = text_len;
                                        } else {
                                            // Skip inner children of non-string / empty cells cleanly.
                                            let end_name = ce.name().as_ref().to_owned();
                                            let mut skip_buf = Vec::with_capacity(128);
                                            if xml
                                                .read_to_end_into(QName(&end_name), &mut skip_buf)
                                                .is_err()
                                            {
                                                if xml.get_ref().get_ref().is_exceeded() {
                                                    return Err(IoError::ResourceLimitExceeded {
                                                        context: "content.xml".to_string(),
                                                        detail: format!(
                                                            "decompressed ODS content.xml exceeds limit ({content_cap} bytes)"
                                                        ),
                                                    });
                                                }
                                                return Ok(());
                                            }
                                        }

                                        // Mirror `calamine::ods::read_row` column accounting.
                                        let capped_empty = pending_empty_cols
                                            .min(ODS_MAX_COLUMNS.saturating_sub(cur_col));
                                        cur_col = cur_col.saturating_add(capped_empty);
                                        pending_empty_cols = 0;

                                        let remaining_cols =
                                            ODS_MAX_COLUMNS.saturating_sub(cur_col);
                                        let capped_repeats = raw_col_repeats.min(remaining_cols);

                                        if !has_val && !has_fmla {
                                            pending_empty_cols = capped_repeats;
                                        } else if capped_repeats > 0 {
                                            let c_start = cur_col;
                                            let c_end = cur_col + capped_repeats - 1;
                                            cur_col += capped_repeats;
                                            if has_val {
                                                row_has_val = true;
                                                row_min_val_col = row_min_val_col.min(c_start);
                                                row_max_val_col = row_max_val_col.max(c_end);
                                                row_val_utf8 = row_val_utf8.saturating_add(
                                                    capped_repeats.saturating_mul(cell_val_len),
                                                );
                                            }
                                            if has_fmla {
                                                row_has_fmla = true;
                                                row_min_fmla_col = row_min_fmla_col.min(c_start);
                                                row_max_fmla_col = row_max_fmla_col.max(c_end);
                                                row_fmla_utf8 = row_fmla_utf8.saturating_add(
                                                    capped_repeats.saturating_mul(cell_fmla_len),
                                                );
                                            }
                                            if row_val_utf8 > options.max_bytes
                                                && capped_row_repeats > 0
                                            {
                                                return Err(IoError::ResourceLimitExceeded {
                                                    context: format!("worksheet '{table_name}'"),
                                                    detail: format!(
                                                        "ODS row text ({row_val_utf8} bytes) exceeds max_bytes ({} bytes)",
                                                        options.max_bytes
                                                    ),
                                                });
                                            }
                                        }
                                    }
                                    Ok(Event::End(ce))
                                        if ce.name().as_ref() == "table:table-row" =>
                                    {
                                        break;
                                    }
                                    Ok(Event::Eof) => break,
                                    Err(_) => {
                                        if xml.get_ref().get_ref().is_exceeded() {
                                            return Err(IoError::ResourceLimitExceeded {
                                                context: "content.xml".to_string(),
                                                detail: format!(
                                                    "decompressed ODS content.xml exceeds limit ({content_cap} bytes)"
                                                ),
                                            });
                                        }
                                        return Ok(());
                                    }
                                    _ => {}
                                }
                            }

                            raw_pushed_cells = raw_pushed_cells.saturating_add(cur_col);
                            let raw_vec_bytes = raw_pushed_cells
                                .saturating_mul(size_of::<Data>() + size_of::<String>());
                            if raw_vec_bytes > calamine_byte_cap {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: format!("worksheet '{table_name}'"),
                                    detail: format!(
                                        "ODS raw cell buffer ({raw_vec_bytes} bytes) exceeds max_bytes ({} bytes)",
                                        options.max_bytes
                                    ),
                                });
                            }

                            if capped_row_repeats > 0 {
                                let row_end = cur_row + capped_row_repeats - 1;
                                if row_has_val {
                                    if min_val_row.is_none() {
                                        min_val_row = Some(cur_row);
                                    }
                                    max_val_row = row_end;
                                    min_val_col = min_val_col.min(row_min_val_col);
                                    max_val_col = max_val_col.max(row_max_val_col);
                                    sheet_val_utf8 = sheet_val_utf8.saturating_add(
                                        capped_row_repeats.saturating_mul(row_val_utf8),
                                    );
                                }
                                if row_has_fmla {
                                    if min_fmla_row.is_none() {
                                        min_fmla_row = Some(cur_row);
                                    }
                                    max_fmla_row = row_end;
                                    min_fmla_col = min_fmla_col.min(row_min_fmla_col);
                                    max_fmla_col = max_fmla_col.max(row_max_fmla_col);
                                    sheet_fmla_utf8 = sheet_fmla_utf8.saturating_add(
                                        capped_row_repeats.saturating_mul(row_fmla_utf8),
                                    );
                                }
                                cur_row = cur_row.saturating_add(capped_row_repeats);

                                check_ods_table_budgets(
                                    &table_name,
                                    in_scope,
                                    min_val_row,
                                    max_val_row,
                                    min_val_col,
                                    max_val_col,
                                    sheet_val_utf8,
                                    min_fmla_row,
                                    max_fmla_row,
                                    min_fmla_col,
                                    max_fmla_col,
                                    sheet_fmla_utf8,
                                    cum_ods_retained_bytes,
                                    cum_target_cells,
                                    cum_target_dense_bytes,
                                    calamine_byte_cap,
                                    options,
                                )?;
                            }
                        }
                        Ok(Event::End(re)) if re.name().as_ref() == "table:table" => break,
                        Ok(Event::Eof) => break,
                        Err(_) => {
                            if xml.get_ref().get_ref().is_exceeded() {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: "content.xml".to_string(),
                                    detail: format!(
                                        "decompressed ODS content.xml exceeds limit ({content_cap} bytes)"
                                    ),
                                });
                            }
                            return Ok(());
                        }
                        _ => {}
                    }
                }

                let (retained, target_cells, target_dense) = check_ods_table_budgets(
                    &table_name,
                    in_scope,
                    min_val_row,
                    max_val_row,
                    min_val_col,
                    max_val_col,
                    sheet_val_utf8,
                    min_fmla_row,
                    max_fmla_row,
                    min_fmla_col,
                    max_fmla_col,
                    sheet_fmla_utf8,
                    cum_ods_retained_bytes,
                    cum_target_cells,
                    cum_target_dense_bytes,
                    calamine_byte_cap,
                    options,
                )?;
                cum_ods_retained_bytes = cum_ods_retained_bytes.saturating_add(retained);
                if in_scope {
                    cum_target_cells = cum_target_cells.saturating_add(target_cells);
                    cum_target_dense_bytes = cum_target_dense_bytes.saturating_add(target_dense);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => {
                if xml.get_ref().get_ref().is_exceeded() {
                    return Err(IoError::ResourceLimitExceeded {
                        context: "content.xml".to_string(),
                        detail: format!(
                            "decompressed ODS content.xml exceeds limit ({content_cap} bytes)"
                        ),
                    });
                }
                break;
            }
            _ => {}
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_ods_table_budgets(
    table_name: &str,
    in_scope: bool,
    min_val_row: Option<usize>,
    max_val_row: usize,
    min_val_col: usize,
    max_val_col: usize,
    sheet_val_utf8: usize,
    min_fmla_row: Option<usize>,
    max_fmla_row: usize,
    min_fmla_col: usize,
    max_fmla_col: usize,
    sheet_fmla_utf8: usize,
    cum_ods_retained_bytes: usize,
    cum_target_cells: usize,
    cum_target_dense_bytes: usize,
    calamine_byte_cap: usize,
    options: &ExcelReadOptions,
) -> Result<(usize, usize, usize), IoError> {
    let val_range_cells = if let Some(r0) = min_val_row {
        let rows = (max_val_row - r0).saturating_add(1);
        let cols = (max_val_col - min_val_col).saturating_add(1);
        rows.checked_mul(cols)
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{table_name}'"),
                detail: "ODS worksheet dimensions overflowed usize".to_string(),
            })?
    } else {
        0
    };

    let fmla_range_cells = if let Some(r0) = min_fmla_row {
        let rows = (max_fmla_row - r0).saturating_add(1);
        let cols = (max_fmla_col - min_fmla_col).saturating_add(1);
        rows.checked_mul(cols)
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{table_name}'"),
                detail: "ODS formula range dimensions overflowed usize".to_string(),
            })?
    } else {
        0
    };

    if val_range_cells > ODS_CALAMINE_MAX_CELLS || fmla_range_cells > ODS_CALAMINE_MAX_CELLS {
        return Err(IoError::ResourceLimitExceeded {
            context: format!("worksheet '{table_name}'"),
            detail: format!(
                "ODS expanded cell count ({}) exceeds limit ({})",
                val_range_cells.max(fmla_range_cells),
                options.max_sheet_cells.min(ODS_CALAMINE_MAX_CELLS)
            ),
        });
    }

    let a1_cells = if min_val_row.is_some() {
        let h = max_val_row.saturating_add(1);
        let w = max_val_col.saturating_add(1);
        h.checked_mul(w)
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{table_name}'"),
                detail: format!("ODS worksheet bounding box {h}x{w} overflowed usize"),
            })?
    } else {
        0
    };

    let dense_bytes = dense_arena_bytes(a1_cells, sheet_val_utf8).ok_or_else(|| {
        IoError::ResourceLimitExceeded {
            context: format!("worksheet '{table_name}'"),
            detail: "ODS DenseTable byte estimate overflowed usize".to_string(),
        }
    })?;

    if in_scope {
        if a1_cells > options.max_sheet_cells {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{table_name}'"),
                detail: format!(
                    "ODS worksheet dimensions ({a1_cells} cells) exceed max_sheet_cells ({})",
                    options.max_sheet_cells
                ),
            });
        }
        let wb_cells = cum_target_cells.checked_add(a1_cells).ok_or_else(|| {
            IoError::ResourceLimitExceeded {
                context: format!("worksheet '{table_name}'"),
                detail: "cumulative workbook cell count overflowed usize".to_string(),
            }
        })?;
        if wb_cells > options.max_workbook_cells {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{table_name}'"),
                detail: format!(
                    "cumulative workbook cells ({wb_cells}) exceed max_workbook_cells ({})",
                    options.max_workbook_cells
                ),
            });
        }
        let wb_dense = cum_target_dense_bytes
            .checked_add(dense_bytes)
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{table_name}'"),
                detail: "cumulative workbook byte footprint overflowed usize".to_string(),
            })?;
        if wb_dense > options.max_bytes {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{table_name}'"),
                detail: format!(
                    "cumulative workbook footprint ({wb_dense} bytes) exceeds max_bytes ({} bytes)",
                    options.max_bytes
                ),
            });
        }
    }

    // `calamine::Ods::new()` retains all tables' `Range<Data>` + `Range<String>` simultaneously;
    // `Ods::worksheet_range` clones the target `Range<Data>` twice (`.to_owned()` + `HeaderRow::Row(0)`),
    // and `range_to_dense_table_with_options` materializes `DenseTable` + intermediate cells.
    let val_range_bytes = val_range_cells
        .checked_mul(size_of::<Data>())
        .and_then(|b| b.checked_add(sheet_val_utf8))
        .ok_or_else(|| IoError::ResourceLimitExceeded {
            context: format!("worksheet '{table_name}'"),
            detail: "ODS parser memory estimate overflowed usize".to_string(),
        })?;
    let fmla_range_bytes = fmla_range_cells
        .checked_mul(size_of::<String>())
        .and_then(|b| b.checked_add(sheet_fmla_utf8))
        .ok_or_else(|| IoError::ResourceLimitExceeded {
            context: format!("worksheet '{table_name}'"),
            detail: "ODS formula parser memory estimate overflowed usize".to_string(),
        })?;
    let retained_bytes = val_range_bytes
        .checked_add(fmla_range_bytes)
        .ok_or_else(|| IoError::ResourceLimitExceeded {
            context: format!("worksheet '{table_name}'"),
            detail: "ODS retained memory estimate overflowed usize".to_string(),
        })?;

    let extra_in_scope_peak = if in_scope {
        // Two clones in `Ods::worksheet_range` + conversion working set + `DenseArena`.
        val_range_cells
            .checked_mul(
                size_of::<Data>()
                    .saturating_mul(2)
                    .saturating_add(size_of::<String>()),
            )
            .and_then(|b| b.checked_add(dense_bytes))
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{table_name}'"),
                detail: "ODS peak memory estimate overflowed usize".to_string(),
            })?
    } else {
        0
    };

    let peak_bytes = cum_ods_retained_bytes
        .checked_add(retained_bytes)
        .and_then(|b| b.checked_add(extra_in_scope_peak))
        .ok_or_else(|| IoError::ResourceLimitExceeded {
            context: format!("worksheet '{table_name}'"),
            detail: "ODS total peak memory estimate overflowed usize".to_string(),
        })?;

    if peak_bytes > calamine_byte_cap {
        return Err(IoError::ResourceLimitExceeded {
            context: format!("worksheet '{table_name}'"),
            detail: format!(
                "ODS eager materialization footprint ({peak_bytes} bytes for {val_range_cells} cells) exceeds max_bytes ({} bytes)",
                options.max_bytes
            ),
        });
    }

    Ok((retained_bytes, a1_cells, dense_bytes))
}

// ============================================================================
// OLE2 Compound File Binary + BIFF5/BIFF8 (`.xls`) pre-scanner
// ============================================================================

#[inline]
fn le_u16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
fn le_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
fn le_u64(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_cfb_sector<RS: Read + Seek>(
    reader: &mut RS,
    sector_id: u32,
    sector_size: usize,
    file_len: u64,
    out: &mut [u8],
) -> Result<usize, IoError> {
    let offset = (sector_id as u64)
        .checked_add(1)
        .and_then(|n| n.checked_mul(sector_size as u64))
        .ok_or_else(|| IoError::InvalidExcel("OLE2 sector offset overflow".to_string()))?;
    if offset >= file_len {
        return Err(IoError::InvalidExcel(format!(
            "OLE2 sector {sector_id} offset ({offset}) is at or beyond EOF ({file_len})"
        )));
    }
    reader.seek(SeekFrom::Start(offset))?;
    let mut filled = 0usize;
    let to_read = out.len().min((file_len - offset) as usize);
    while filled < to_read {
        let k = reader.read(&mut out[filled..to_read])?;
        if k == 0 {
            break;
        }
        filled += k;
    }
    Ok(filled)
}

fn read_cfb_chain<RS: Read + Seek>(
    reader: &mut RS,
    mut sector_id: u32,
    fats: &[u32],
    sector_size: usize,
    file_len: u64,
    max_len: usize,
    hard_cap: usize,
) -> Result<Vec<u8>, IoError> {
    let mut out = Vec::new();
    let mut visited: FxHashSet<u32> = FxHashSet::default();
    let mut sector_buf = vec![0u8; sector_size];
    let target_len = max_len.min(hard_cap);

    while sector_id != CFB_ENDOFCHAIN {
        if sector_id >= CFB_RESERVED_SECTORS {
            return Err(IoError::InvalidExcel(format!(
                "invalid reserved OLE2 sector {sector_id:#x} in chain"
            )));
        }
        if !visited.insert(sector_id) {
            return Err(IoError::InvalidExcel(format!(
                "corrupted OLE2 FAT cycle at sector {sector_id}"
            )));
        }
        let n = read_cfb_sector(reader, sector_id, sector_size, file_len, &mut sector_buf)?;
        if n == 0 {
            return Err(IoError::InvalidExcel(format!(
                "empty OLE2 sector {sector_id} in chain"
            )));
        }
        if max_len == usize::MAX {
            if out.len().saturating_add(n) > hard_cap {
                return Err(IoError::ResourceLimitExceeded {
                    context: "OLE2 directory".to_string(),
                    detail: format!("OLE2 stream chain exceeds limit ({hard_cap} bytes)"),
                });
            }
            out.extend_from_slice(&sector_buf[..n]);
        } else {
            let rem = target_len.saturating_sub(out.len());
            let take = n.min(rem);
            out.extend_from_slice(&sector_buf[..take]);
            if out.len() >= target_len {
                break;
            }
        }
        let Some(&next_id) = fats.get(sector_id as usize) else {
            return Err(IoError::InvalidExcel(format!(
                "OLE2 FAT index {sector_id} out of bounds (FAT len {})",
                fats.len()
            )));
        };
        if next_id != CFB_ENDOFCHAIN && n < sector_size {
            return Err(IoError::InvalidExcel(format!(
                "truncated OLE2 sector {sector_id} ({n} < {sector_size} bytes) before chain end"
            )));
        }
        sector_id = next_id;
    }
    Ok(out)
}

fn read_cfb_mini_chain(
    ministream: &[u8],
    mut sector_id: u32,
    mini_fats: &[u32],
    len: usize,
) -> Result<Vec<u8>, IoError> {
    let mut out = Vec::with_capacity(len.min(64 * 1024));
    let mut visited: FxHashSet<u32> = FxHashSet::default();
    while sector_id != CFB_ENDOFCHAIN && out.len() < len {
        if sector_id >= CFB_RESERVED_SECTORS {
            return Err(IoError::InvalidExcel(format!(
                "invalid reserved OLE2 mini-sector {sector_id:#x} in chain"
            )));
        }
        if !visited.insert(sector_id) {
            return Err(IoError::InvalidExcel(format!(
                "corrupted OLE2 mini-FAT cycle at mini-sector {sector_id}"
            )));
        }
        let start = (sector_id as usize).saturating_mul(64);
        if start >= ministream.len() {
            return Err(IoError::InvalidExcel(format!(
                "OLE2 mini-sector {sector_id} beyond ministream end ({})",
                ministream.len()
            )));
        }
        let end = start.saturating_add(64).min(ministream.len());
        let n = end - start;
        let rem = len.saturating_sub(out.len());
        let take = n.min(rem);
        out.extend_from_slice(&ministream[start..start + take]);
        if out.len() >= len {
            break;
        }
        let Some(&next_id) = mini_fats.get(sector_id as usize) else {
            return Err(IoError::InvalidExcel(format!(
                "OLE2 mini-FAT index {sector_id} out of bounds (mini-FAT len {})",
                mini_fats.len()
            )));
        };
        if next_id != CFB_ENDOFCHAIN && n < 64 {
            return Err(IoError::InvalidExcel(format!(
                "truncated OLE2 mini-sector {sector_id} before chain end"
            )));
        }
        sector_id = next_id;
    }
    Ok(out)
}

fn extract_ole2_workbook_stream<RS: Read + Seek>(
    reader: &mut RS,
    options: &ExcelReadOptions,
) -> Result<Option<Vec<u8>>, IoError> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(0))?;
    if file_len < 512 {
        return Ok(None);
    }

    let mut hdr = [0u8; 512];
    if read_prefix(reader, &mut hdr)? < 512 || hdr[..8] != OLE2_MAGIC {
        return Ok(None);
    }

    let version = le_u16(&hdr, 26).unwrap_or(3);
    let sector_size = match le_u16(&hdr, 30) {
        Some(0x0009) => 512usize,
        Some(0x000C) => {
            if file_len < 4096 {
                return Ok(None);
            }
            4096usize
        }
        _ => return Ok(None),
    };
    if le_u16(&hdr, 32) != Some(0x0006) {
        return Ok(None);
    }

    let Some(dir_start) = le_u32(&hdr, 48) else {
        return Ok(None);
    };
    let Some(mini_fat_start) = le_u32(&hdr, 60) else {
        return Ok(None);
    };
    let mini_fat_len = le_u32(&hdr, 64).unwrap_or(0) as usize;
    let mut difat_sector = le_u32(&hdr, 68).unwrap_or(CFB_ENDOFCHAIN);

    let max_sectors = (file_len / sector_size as u64).saturating_add(1) as usize;
    let stream_hard_cap = (options.max_bytes.saturating_mul(2)).max(1024 * 1024);

    // Collect DIFAT sector list (109 inline entries + DIFAT continuation chain with cycle guard).
    let mut difat: Vec<u32> = Vec::with_capacity(109);
    for chunk in hdr[76..512].as_chunks::<4>().0 {
        difat.push(u32::from_le_bytes(*chunk));
    }
    let mut difat_visited: FxHashSet<u32> = FxHashSet::default();
    let mut sector_buf = vec![0u8; sector_size];
    while difat_sector < CFB_RESERVED_SECTORS {
        if !difat_visited.insert(difat_sector) || difat_visited.len() > max_sectors {
            return Err(IoError::InvalidExcel(
                "corrupted OLE2 DIFAT chain".to_string(),
            ));
        }
        let n = read_cfb_sector(reader, difat_sector, sector_size, file_len, &mut sector_buf)?;
        if n < sector_size {
            return Err(IoError::InvalidExcel(
                "truncated OLE2 DIFAT sector".to_string(),
            ));
        }
        for chunk in sector_buf[..n].as_chunks::<4>().0 {
            difat.push(u32::from_le_bytes(*chunk));
        }
        let Some(next_sec) = difat.pop() else {
            break;
        };
        difat_sector = next_sec;
    }
    if difat_sector != CFB_ENDOFCHAIN
        && difat_sector >= CFB_RESERVED_SECTORS
        && difat_sector != 0xFFFF_FFFF
    {
        return Err(IoError::InvalidExcel(
            "invalid reserved OLE2 DIFAT sector".to_string(),
        ));
    }

    // Build FAT table from DIFAT entries (bounded by file size).
    let max_fat_entries = max_sectors.saturating_add(sector_size / 4);
    let mut fats: Vec<u32> = Vec::new();
    let mut fat_visited: FxHashSet<u32> = FxHashSet::default();
    for id in difat.into_iter().filter(|&id| id < CFB_DIFSECT) {
        if !fat_visited.insert(id) {
            return Err(IoError::InvalidExcel(
                "duplicate sector in OLE2 DIFAT".to_string(),
            ));
        }
        let n = read_cfb_sector(reader, id, sector_size, file_len, &mut sector_buf)?;
        for chunk in sector_buf[..n].as_chunks::<4>().0 {
            fats.push(u32::from_le_bytes(*chunk));
        }
        if fats.len() > max_fat_entries.saturating_mul(2) {
            return Err(IoError::ResourceLimitExceeded {
                context: "OLE2 FAT".to_string(),
                detail: "OLE2 FAT table exceeds container sector bound".to_string(),
            });
        }
    }

    let dir_cap = (file_len as usize).min(stream_hard_cap).max(sector_size);
    let dir_bytes = read_cfb_chain(
        reader,
        dir_start,
        &fats,
        sector_size,
        file_len,
        usize::MAX,
        dir_cap,
    )?;

    struct DirEntry {
        name: String,
        start: u32,
        len: usize,
    }

    let mut dirs = Vec::new();
    for chunk in dir_bytes.as_chunks::<128>().0 {
        let mut name = encoding_rs::UTF_16LE.decode(&chunk[..64]).0.into_owned();
        if let Some(nul) = name.find('\0') {
            name.truncate(nul);
        }
        let start = le_u32(chunk, 116).unwrap_or(CFB_ENDOFCHAIN);
        let len_u64 = if sector_size == 512 {
            le_u32(chunk, 120).unwrap_or(0) as u64
        } else {
            le_u64(chunk, 120).unwrap_or(0)
        };
        let len = usize::try_from(len_u64).unwrap_or(usize::MAX);
        dirs.push(DirEntry { name, start, len });
    }

    if dirs.is_empty() || (version != 3 && dirs[0].start == CFB_ENDOFCHAIN) {
        return Ok(None);
    }

    // `calamine::cfb::Cfb::new` unconditionally loads `dirs[0]` (Root Ministream) and `mini_fat`
    // whenever `mini_fat_len > 0`, BEFORE looking up any stream (`R3-01` Path B).
    let (ministream, mini_fats) = if mini_fat_len > 0 {
        if dirs[0].len > stream_hard_cap {
            return Err(IoError::ResourceLimitExceeded {
                context: "OLE2 Root Ministream".to_string(),
                detail: format!(
                    "Root Ministream length ({} bytes) exceeds limit ({stream_hard_cap} bytes)",
                    dirs[0].len
                ),
            });
        }
        let Some(minifat_bytes_len) = mini_fat_len.checked_mul(sector_size) else {
            return Err(IoError::ResourceLimitExceeded {
                context: "OLE2 MiniFAT".to_string(),
                detail: "OLE2 MiniFAT byte length overflowed usize".to_string(),
            });
        };
        if minifat_bytes_len > stream_hard_cap {
            return Err(IoError::ResourceLimitExceeded {
                context: "OLE2 MiniFAT".to_string(),
                detail: format!(
                    "OLE2 MiniFAT length ({minifat_bytes_len} bytes) exceeds limit ({stream_hard_cap} bytes)"
                ),
            });
        }
        let ms = read_cfb_chain(
            reader,
            dirs[0].start,
            &fats,
            sector_size,
            file_len,
            dirs[0].len,
            stream_hard_cap,
        )?;
        let mf_raw = read_cfb_chain(
            reader,
            mini_fat_start,
            &fats,
            sector_size,
            file_len,
            minifat_bytes_len,
            stream_hard_cap,
        )?;
        let mf: Vec<u32> = mf_raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        (ms, mf)
    } else {
        (Vec::new(), Vec::new())
    };

    // Also pre-validate property streams read eagerly by `calamine::Xls` (`\x05SummaryInformation`
    // and `\x05DocumentSummaryInformation`).
    for prop_name in ["\u{5}SummaryInformation", "\u{5}DocumentSummaryInformation"] {
        if let Some(prop_dir) = dirs
            .iter()
            .find(|d| d.name.as_bytes().eq_ignore_ascii_case(prop_name.as_bytes()))
        {
            if prop_dir.len > stream_hard_cap {
                return Err(IoError::ResourceLimitExceeded {
                    context: "OLE2 SummaryInformation stream".to_string(),
                    detail: format!(
                        "OLE2 property stream length ({} bytes) exceeds limit ({stream_hard_cap} bytes)",
                        prop_dir.len
                    ),
                });
            }
            if prop_dir.len < 4096 {
                let _ = read_cfb_mini_chain(&ministream, prop_dir.start, &mini_fats, prop_dir.len)?;
            } else {
                let _ = read_cfb_chain(
                    reader,
                    prop_dir.start,
                    &fats,
                    sector_size,
                    file_len,
                    prop_dir.len,
                    stream_hard_cap,
                )?;
            }
        }
    }

    let wb_dir = dirs
        .iter()
        .find(|d| d.name.eq_ignore_ascii_case("Workbook"))
        .or_else(|| dirs.iter().find(|d| d.name.eq_ignore_ascii_case("Book")));
    let Some(wb_dir) = wb_dir else {
        return Ok(None);
    };

    if wb_dir.len > stream_hard_cap {
        return Err(IoError::ResourceLimitExceeded {
            context: "OLE2 Workbook stream".to_string(),
            detail: format!(
                "Workbook stream length ({} bytes) exceeds limit ({stream_hard_cap} bytes)",
                wb_dir.len
            ),
        });
    }

    let stream = if wb_dir.len < 4096 {
        read_cfb_mini_chain(&ministream, wb_dir.start, &mini_fats, wb_dir.len)?
    } else {
        read_cfb_chain(
            reader,
            wb_dir.start,
            &fats,
            sector_size,
            file_len,
            wb_dir.len,
            stream_hard_cap,
        )?
    };

    Ok(Some(stream))
}

fn decode_biff_short_string(data: &[u8], is_biff8: bool, codepage: u16) -> Option<String> {
    if is_biff8 {
        if data.len() < 2 {
            return None;
        }
        let cch = data[0] as usize;
        let high_byte = (data[1] & 0x01) != 0;
        let body = &data[2..];
        let mut s = String::with_capacity(cch);
        if high_byte {
            let take = (body.len() / 2).min(cch);
            s.push_str(&encoding_rs::UTF_16LE.decode(&body[..take * 2]).0);
        } else {
            let take = body.len().min(cch);
            for &b in &body[..take] {
                s.push(char::from(b));
            }
        }
        s.retain(|c| c != '\0');
        Some(s)
    } else {
        if data.is_empty() {
            return None;
        }
        let cch = data[0] as usize;
        let body = &data[1..];
        let take = body.len().min(cch);
        let slice = &body[..take];
        let enc = match codepage {
            936 => encoding_rs::GB18030,
            932 => encoding_rs::SHIFT_JIS,
            950 | 951 => encoding_rs::BIG5,
            949 => encoding_rs::EUC_KR,
            65001 => encoding_rs::UTF_8,
            _ => encoding_rs::WINDOWS_1252,
        };
        let mut s = enc.decode(slice).0.into_owned();
        s.retain(|c| c != '\0');
        Some(s)
    }
}

struct BiffRecord<'a> {
    typ: u16,
    data: &'a [u8],
    continues: Vec<&'a [u8]>,
}

struct BiffRecordIter<'a> {
    stream: &'a [u8],
}

impl<'a> Iterator for BiffRecordIter<'a> {
    type Item = BiffRecord<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.stream.len() < 4 {
            return None;
        }
        let typ = u16::from_le_bytes([self.stream[0], self.stream[1]]);
        let len = u16::from_le_bytes([self.stream[2], self.stream[3]]) as usize;
        let end = 4usize.checked_add(len)?;
        if self.stream.len() < end {
            return None;
        }
        let data = &self.stream[4..end];
        self.stream = &self.stream[end..];
        let mut continues = Vec::new();
        // Collect any immediately following CONTINUE (`0x003C`) records.
        while self.stream.len() >= 4
            && u16::from_le_bytes([self.stream[0], self.stream[1]]) == 0x003C
        {
            let clen = u16::from_le_bytes([self.stream[2], self.stream[3]]) as usize;
            let Some(cend) = 4usize.checked_add(clen) else {
                break;
            };
            if self.stream.len() < cend {
                break;
            }
            continues.push(&self.stream[4..cend]);
            self.stream = &self.stream[cend..];
        }
        Some(BiffRecord {
            typ,
            data,
            continues,
        })
    }
}

struct BiffSstCursor<'a> {
    cur: &'a [u8],
    conts: &'a [&'a [u8]],
    cont_idx: usize,
}

impl<'a> BiffSstCursor<'a> {
    fn advance_continue(&mut self) -> bool {
        if self.cont_idx < self.conts.len() {
            self.cur = self.conts[self.cont_idx];
            self.cont_idx += 1;
            true
        } else {
            false
        }
    }

    fn skip_bytes(&mut self, mut n: usize) -> bool {
        while n > 0 {
            if self.cur.is_empty() && !self.advance_continue() {
                return false;
            }
            let take = n.min(self.cur.len());
            self.cur = &self.cur[take..];
            n -= take;
        }
        true
    }

    fn skip_chars(&mut self, mut cch: usize, mut high_byte: bool) -> Option<usize> {
        let mut est_utf8 = 0usize;
        while cch > 0 {
            if self.cur.is_empty() {
                if !self.advance_continue() {
                    return None;
                }
                let Some(&cont_flag) = self.cur.first() else {
                    continue;
                };
                high_byte = (cont_flag & 0x01) != 0;
                self.cur = &self.cur[1..];
            }
            let bytes_per_char = if high_byte { 2 } else { 1 };
            let avail_chars = self.cur.len() / bytes_per_char;
            if avail_chars == 0 {
                return None;
            }
            let take_chars = cch.min(avail_chars);
            let byte_span = take_chars * bytes_per_char;
            if high_byte {
                est_utf8 = est_utf8
                    .saturating_add(encoding_rs::UTF_16LE.decode(&self.cur[..byte_span]).0.len());
            } else {
                est_utf8 = est_utf8.saturating_add(take_chars);
            }
            self.cur = &self.cur[byte_span..];
            cch -= take_chars;
        }
        Some(est_utf8)
    }
}

fn precheck_biff_sst(
    data: &[u8],
    continues: &[&[u8]],
    options: &ExcelReadOptions,
) -> Result<(), IoError> {
    const CTX: &str = "OLE2 BIFF8 SST";
    if data.len() < 8 {
        return Ok(());
    }
    let mut cursor = BiffSstCursor {
        cur: &data[8..],
        conts: continues,
        cont_idx: 0,
    };
    let mut si_count = 0usize;
    let mut sst_text_bytes = 0usize;

    while !cursor.cur.is_empty() || cursor.advance_continue() {
        si_count = si_count
            .checked_add(1)
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: CTX.to_string(),
                detail: "BIFF8 SST string count overflowed usize".to_string(),
            })?;
        if si_count > options.max_workbook_cells {
            return Err(IoError::ResourceLimitExceeded {
                context: CTX.to_string(),
                detail: format!(
                    "BIFF8 SST string count ({si_count}) exceeds max_workbook_cells ({})",
                    options.max_workbook_cells
                ),
            });
        }

        if cursor.cur.is_empty() {
            // Empty CONTINUE record pushes `String::new()` in `calamine::parse_sst`.
            let vec_bytes = si_count
                .saturating_mul(size_of::<String>())
                .saturating_add(sst_text_bytes);
            if vec_bytes > options.max_bytes {
                return Err(IoError::ResourceLimitExceeded {
                    context: CTX.to_string(),
                    detail: format!(
                        "BIFF8 SST metadata ({vec_bytes} bytes) exceeds max_bytes ({} bytes)",
                        options.max_bytes
                    ),
                });
            }
            continue;
        }
        if cursor.cur.len() < 3 {
            break;
        }
        let cch = u16::from_le_bytes([cursor.cur[0], cursor.cur[1]]) as usize;
        let flags = cursor.cur[2];
        cursor.cur = &cursor.cur[3..];
        let high_byte = (flags & 0x01) != 0;

        let mut c_run = 0usize;
        if (flags & 0x08) != 0 {
            if cursor.cur.len() < 2 {
                break;
            }
            c_run = u16::from_le_bytes([cursor.cur[0], cursor.cur[1]]) as usize;
            cursor.cur = &cursor.cur[2..];
        }
        let mut cb_ext_rst = 0usize;
        if (flags & 0x04) != 0 {
            if cursor.cur.len() < 4 {
                break;
            }
            cb_ext_rst = le_u32(cursor.cur, 0).unwrap_or(0) as usize;
            cursor.cur = &cursor.cur[4..];
        }

        let Some(utf8_add) = cursor.skip_chars(cch, high_byte) else {
            break;
        };
        sst_text_bytes = sst_text_bytes.saturating_add(utf8_add);

        let vec_bytes = si_count
            .saturating_mul(size_of::<String>())
            .saturating_add(sst_text_bytes);
        let arena_est = dense_arena_bytes(si_count, sst_text_bytes);
        if vec_bytes > options.max_bytes || arena_est.is_none_or(|b| b > options.max_bytes) {
            return Err(IoError::ResourceLimitExceeded {
                context: CTX.to_string(),
                detail: format!(
                    "BIFF8 SST ({si_count} entries, {sst_text_bytes} UTF-8 bytes) exceeds max_bytes ({} bytes)",
                    options.max_bytes
                ),
            });
        }

        if !cursor.skip_bytes(c_run.saturating_mul(4)) || !cursor.skip_bytes(cb_ext_rst) {
            break;
        }
    }

    Ok(())
}

fn precheck_ole2_xls<RS: Read + Seek>(
    reader: &mut RS,
    sheet_name: Option<&str>,
    options: &ExcelReadOptions,
) -> Result<(), IoError> {
    let Some(stream) = extract_ole2_workbook_stream(reader, options)? else {
        return Ok(());
    };

    let mut is_biff8 = true;
    let mut codepage = 1200u16;
    let mut bound_sheets: Vec<(usize, bool, String)> = Vec::new();

    for rec in (BiffRecordIter { stream: &stream }) {
        match rec.typ {
            // FilePass (encrypted workbook) -> let calamine report Password error cleanly.
            0x002F if le_u16(rec.data, 0).is_some_and(|v| v != 0) => return Ok(()),
            // CodePage
            0x0042 => {
                if let Some(cp) = le_u16(rec.data, 0) {
                    codepage = cp;
                }
            }
            // BOF
            0x0809 => {
                if let Some(ver) = le_u16(rec.data, 0) {
                    let dt = le_u16(rec.data, 2).unwrap_or(0);
                    is_biff8 = match ver {
                        0x0200 | 0x0002 | 0x0007 | 0x0300 | 0x0400 | 0x0500 => false,
                        0x0600 => true,
                        0 => dt != 0x1000,
                        _ => true,
                    };
                }
            }
            // SST (0x00FC)
            0x00FC if is_biff8 => {
                precheck_biff_sst(rec.data, &rec.continues, options)?;
            }
            // BoundSheet8 (0x0085)
            0x0085 if rec.data.len() >= 6 => {
                let pos = le_u32(rec.data, 0).unwrap_or(0) as usize;
                let is_worksheet = rec.data[5] == 0x00;
                if let Some(name) = decode_biff_short_string(&rec.data[6..], is_biff8, codepage) {
                    bound_sheets.push((pos, is_worksheet, name));
                }
            }
            // EOF of workbook globals substream
            0x000A => break,
            _ => {}
        }
    }

    let calamine_byte_cap = options.max_bytes.max(1024 * 1024);
    let mut cum_calamine_range_bytes = 0usize;
    let mut cum_target_cells = 0usize;
    let mut cum_target_dense_bytes = 0usize;

    for (pos, is_worksheet, name) in bound_sheets {
        if pos >= stream.len() {
            continue;
        }
        let in_scope = is_worksheet && (sheet_name.is_none() || sheet_name == Some(name.as_str()));

        let mut seen_sheet_bof = false;
        let mut substream_depth = 0usize;
        let mut max_dims_reserve_cells = 0usize;
        let mut max_dims_logical_cells = 0usize;
        let mut has_cell = false;
        let mut min_r = u32::MAX;
        let mut max_r = 0u32;
        let mut min_c = u32::MAX;
        let mut max_c = 0u32;
        let mut cell_records = 0usize;
        let mut has_formula = false;
        let mut min_fr = u32::MAX;
        let mut max_fr = 0u32;
        let mut min_fc = u32::MAX;
        let mut max_fc = 0u32;

        for rec in (BiffRecordIter {
            stream: &stream[pos..],
        }) {
            if substream_depth > 0 {
                match rec.typ {
                    0x0809 => substream_depth += 1,
                    0x000A => substream_depth -= 1,
                    _ => {}
                }
                continue;
            }
            match rec.typ {
                0x0809 => {
                    if seen_sheet_bof {
                        substream_depth += 1;
                    } else {
                        seen_sheet_bof = true;
                    }
                }
                // DIMENSIONS (0x0200)
                0x0200 => {
                    let parsed = match rec.data.len() {
                        10 => Some((
                            le_u16(rec.data, 0).unwrap_or(0) as u32,
                            le_u16(rec.data, 2).unwrap_or(0) as u32,
                            le_u16(rec.data, 4).unwrap_or(0) as u32,
                            le_u16(rec.data, 6).unwrap_or(0) as u32,
                        )),
                        14 | 16 => Some((
                            le_u32(rec.data, 0).unwrap_or(0),
                            le_u32(rec.data, 4).unwrap_or(0),
                            le_u16(rec.data, 8).unwrap_or(0) as u32,
                            le_u16(rec.data, 10).unwrap_or(0) as u32,
                        )),
                        _ => None,
                    };
                    if let Some((rf, rl, mut cf, cl)) = parsed {
                        if cf > 0xFF || cl < cf {
                            cf = 0;
                        }
                        if rl >= 1 && cl >= 1 {
                            let end_r = rl - 1;
                            let end_c = cl - 1;
                            if end_r < rf || end_c < cf {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: format!("worksheet '{name}'"),
                                    detail: format!(
                                        "malformed XLS DIMENSIONS record (rows {rf}..{rl}, cols {cf}..{cl})"
                                    ),
                                });
                            }
                            let rows = (end_r - rf)
                                .checked_add(1)
                                .and_then(|v| usize::try_from(v).ok())
                                .ok_or_else(|| IoError::ResourceLimitExceeded {
                                    context: format!("worksheet '{name}'"),
                                    detail: "XLS DIMENSIONS row span overflowed".to_string(),
                                })?;
                            let cols = (end_c - cf)
                                .checked_add(1)
                                .and_then(|v| usize::try_from(v).ok())
                                .ok_or_else(|| IoError::ResourceLimitExceeded {
                                    context: format!("worksheet '{name}'"),
                                    detail: "XLS DIMENSIONS col span overflowed".to_string(),
                                })?;
                            let dims_cells = rows.checked_mul(cols).ok_or_else(|| {
                                IoError::ResourceLimitExceeded {
                                    context: format!("worksheet '{name}'"),
                                    detail: format!(
                                        "XLS DIMENSIONS {rows}x{cols} overflowed usize"
                                    ),
                                }
                            })?;
                            let a1_dims = (end_r as usize)
                                .checked_add(1)
                                .and_then(|h| {
                                    (end_c as usize)
                                        .checked_add(1)
                                        .and_then(|w| h.checked_mul(w))
                                })
                                .ok_or_else(|| IoError::ResourceLimitExceeded {
                                    context: format!("worksheet '{name}'"),
                                    detail: "XLS DIMENSIONS A1 bounding box overflowed usize"
                                        .to_string(),
                                })?;
                            max_dims_reserve_cells = max_dims_reserve_cells.max(dims_cells);
                            max_dims_logical_cells = max_dims_logical_cells.max(a1_dims);

                            // Immediately guard `calamine`'s `cells.reserve(rows * cols)` allocation!
                            let reserve_bytes = dims_cells
                                .checked_mul(size_of::<Cell<Data>>())
                                .ok_or_else(|| IoError::ResourceLimitExceeded {
                                    context: format!("worksheet '{name}'"),
                                    detail: format!(
                                        "XLS DIMENSIONS {rows}x{cols} cell reservation overflowed"
                                    ),
                                })?;
                            if cum_calamine_range_bytes
                                .checked_add(reserve_bytes)
                                .is_none_or(|b| b > calamine_byte_cap)
                            {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: format!("worksheet '{name}'"),
                                    detail: format!(
                                        "XLS DIMENSIONS {rows}x{cols} ({dims_cells} cells, ~{reserve_bytes} bytes) exceeds max_bytes ({} bytes)",
                                        options.max_bytes
                                    ),
                                });
                            }
                            if in_scope && a1_dims > options.max_sheet_cells {
                                return Err(IoError::ResourceLimitExceeded {
                                    context: format!("worksheet '{name}'"),
                                    detail: format!(
                                        "XLS DIMENSIONS bounding box ({a1_dims} cells) exceeds max_sheet_cells ({})",
                                        options.max_sheet_cells
                                    ),
                                });
                            }
                        } else {
                            // Empty sheet dimensions (`rl == 0 || cl == 0`): `calamine` reserves 1 slot.
                            max_dims_reserve_cells = max_dims_reserve_cells.max(1);
                        }
                    }
                }
                // Cell value records read by `calamine::Xls`: Number, Label, RString, BoolErr, RK, LabelSst, Formula
                0x0203 | 0x0204 | 0x00D6 | 0x0205 | 0x027E | 0x00FD | 0x0006 => {
                    if let (Some(r), Some(c)) = (le_u16(rec.data, 0), le_u16(rec.data, 2)) {
                        let (r, c) = (r as u32, c as u32);
                        has_cell = true;
                        min_r = min_r.min(r);
                        max_r = max_r.max(r);
                        min_c = min_c.min(c);
                        max_c = max_c.max(c);
                        cell_records = cell_records.saturating_add(1);
                        if rec.typ == 0x0006 {
                            has_formula = true;
                            min_fr = min_fr.min(r);
                            max_fr = max_fr.max(r);
                            min_fc = min_fc.min(c);
                            max_fc = max_fc.max(c);
                        }
                    }
                }
                // MulRk (0x00BD): multiple consecutive RK cells in one row
                0x00BD if rec.data.len() >= 6 => {
                    if let (Some(r), Some(c_first), Some(c_last)) = (
                        le_u16(rec.data, 0),
                        le_u16(rec.data, 2),
                        le_u16(rec.data, rec.data.len() - 2),
                    ) {
                        if c_last >= c_first {
                            let (r, c_first, c_last) = (r as u32, c_first as u32, c_last as u32);
                            has_cell = true;
                            min_r = min_r.min(r);
                            max_r = max_r.max(r);
                            min_c = min_c.min(c_first);
                            max_c = max_c.max(c_last);
                            cell_records =
                                cell_records.saturating_add((c_last - c_first) as usize + 1);
                        }
                    }
                }
                0x000A => break,
                _ => {}
            }
        }

        let actual_range_cells = if has_cell {
            let rows = (max_r - min_r) as usize + 1;
            let cols = (max_c - min_c) as usize + 1;
            rows.checked_mul(cols)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{name}'"),
                    detail: format!("XLS cell span {rows}x{cols} overflowed usize"),
                })?
        } else {
            0
        };

        let actual_a1_cells = if has_cell {
            let h = (max_r as usize) + 1;
            let w = (max_c as usize) + 1;
            h.checked_mul(w)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{name}'"),
                    detail: format!("XLS bounding box {h}x{w} overflowed usize"),
                })?
        } else {
            0
        };

        let formula_range_cells = if has_formula {
            let rows = (max_fr - min_fr) as usize + 1;
            let cols = (max_fc - min_fc) as usize + 1;
            rows.checked_mul(cols)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{name}'"),
                    detail: format!("XLS formula span {rows}x{cols} overflowed usize"),
                })?
        } else {
            0
        };

        // 1. Guard `calamine::Xls::parse_workbook` eager peak across ALL sheets.
        let dims_alloc = max_dims_reserve_cells
            .max(cell_records)
            .checked_mul(size_of::<Cell<Data>>())
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{name}'"),
                detail: "XLS cell reservation overflowed usize".to_string(),
            })?;
        let range_alloc = actual_range_cells
            .checked_mul(size_of::<Data>())
            .and_then(|d| {
                formula_range_cells
                    .checked_mul(size_of::<String>())
                    .and_then(|f| d.checked_add(f))
            })
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{name}'"),
                detail: "XLS Range<Data> allocation overflowed usize".to_string(),
            })?;
        let peak_calamine = cum_calamine_range_bytes
            .checked_add(dims_alloc)
            .and_then(|v| v.checked_add(range_alloc))
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{name}'"),
                detail: "XLS workbook memory estimate overflowed usize".to_string(),
            })?;

        if peak_calamine > calamine_byte_cap {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{name}'"),
                detail: format!(
                    "XLS eager workbook footprint ({peak_calamine} bytes) exceeds max_bytes ({} bytes)",
                    options.max_bytes
                ),
            });
        }
        cum_calamine_range_bytes = cum_calamine_range_bytes.saturating_add(range_alloc);

        // 2. Guard logical SheetSense cell & DenseArena byte budgets for in-scope worksheets.
        if in_scope {
            let sheet_cells = actual_a1_cells.max(max_dims_logical_cells);
            if sheet_cells > options.max_sheet_cells {
                return Err(IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{name}'"),
                    detail: format!(
                        "XLS worksheet ({sheet_cells} cells) exceeds max_sheet_cells ({})",
                        options.max_sheet_cells
                    ),
                });
            }
            let wb_cells = cum_target_cells
                .checked_add(actual_a1_cells)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{name}'"),
                    detail: "cumulative workbook cell count overflowed usize".to_string(),
                })?;
            if wb_cells > options.max_workbook_cells {
                return Err(IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{name}'"),
                    detail: format!(
                        "cumulative workbook cells ({wb_cells}) exceed max_workbook_cells ({})",
                        options.max_workbook_cells
                    ),
                });
            }
            let sheet_dense_bytes = dense_arena_bytes(actual_a1_cells, 0).ok_or_else(|| {
                IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{name}'"),
                    detail: "XLS DenseTable byte estimate overflowed usize".to_string(),
                }
            })?;
            let wb_dense_bytes = cum_target_dense_bytes
                .checked_add(sheet_dense_bytes)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{name}'"),
                    detail: "cumulative workbook byte footprint overflowed usize".to_string(),
                })?;
            if wb_dense_bytes > options.max_bytes {
                return Err(IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{name}'"),
                    detail: format!(
                        "cumulative workbook footprint ({wb_dense_bytes} bytes) exceeds max_bytes ({} bytes)",
                        options.max_bytes
                    ),
                });
            }

            cum_target_cells = wb_cells;
            cum_target_dense_bytes = wb_dense_bytes;
        }
    }

    Ok(())
}
