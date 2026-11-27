#![cfg_attr(test, allow(clippy::unwrap_used))]
//! `sheetsense-render`: Human-friendly tabular diff renderers for SheetSense,
//! including Daff-compatible Highlighter tables/CSV, CJK-aligned ANSI terminal tables,
//! HTML standalone pages & fragments (with inline char diff and XSS protection),
//! GitHub/GitLab Markdown pipe tables, and JSON.

pub mod ansi;
pub mod error;
pub mod folding;
pub mod highlighter;
pub mod html;
pub mod json;
pub mod markdown;

pub use ansi::{
    pad_or_truncate_visual, render_ansi, render_ansi_with_options, sanitize_inline_text,
    strip_ansi_codes, AnsiOptions,
};
pub use error::RenderError;
pub use folding::{
    compute_collision_free_arrow, compute_visible_cols, compute_visible_rows, VisibleItem,
};
pub use highlighter::{
    build_highlighter, build_highlighter_with_options, render_highlighter_csv,
    render_highlighter_tsv, HighlighterOptions, HighlighterOutput, HighlighterRowTag,
};
pub use html::{
    escape_html, render_html_fragment, render_html_fragment_with_options, render_html_page,
    render_html_page_with_options, HtmlOptions,
};
pub use json::{render_json, render_json_pretty};
pub use markdown::{
    escape_markdown_cell, render_markdown, render_markdown_with_options, MarkdownOptions,
};
