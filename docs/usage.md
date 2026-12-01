# SheetSense 使用指南与 SDK 集成手册

本文档提供 `SheetSense` 命令行工具（`sheetsense-cli`）、Git 外部差异驱动集成、Rust 高层门面 SDK（`sheetsense`）以及浏览器 WebAssembly / 零 IO 内核接入的完整用法参考。

> 🌐 **在线交互示例页**：[https://oslo254804746.github.io/sheetsense-demo/](https://oslo254804746.github.io/sheetsense-demo/)（完整 Vite + TypeScript + Rust WASM 工程参考见 [sheetsense-demo](https://github.com/oslo254804746/sheetsense-demo)）。

---

## 目录

1. [支持的文件格式、编码与值语义](#1-支持的文件格式编码与值语义)
2. [命令行工具（CLI）完整参考](#2-命令行工具cli完整参考)
3. [Git External Diff Driver 深度集成](#3-git-external-diff-driver-深度集成)
4. [输出格式与 Highlighter 符号说明](#4-输出格式与-highlighter-符号说明)
5. [Rust SDK 详细用法（`sheetsense`）](#5-rust-sdk-详细用法sheetsense)
6. [WebAssembly 与纯内存零拷贝接入](#6-webassembly-与纯内存零拷贝接入)

---

## 1. 支持的文件格式、编码与值语义

| 类别 | 扩展名 / 格式 | 解析特性说明 |
| :--- | :--- | :--- |
| **分隔符文本表** | `.csv`, `.tsv`（及 `;` / `\|` 分隔文本） | 自动探测 `UTF-8`、`UTF-8 BOM`、`UTF-16 LE/BE BOM`、`GB18030`（兼容 `GBK`/`GB2312`），支持 `--encoding` 强制指定与 `--strict-encoding` 严格校验；RFC 4180 引号一致的分隔符嗅探及 `-d` 覆盖；锯齿行流式限额保护并按最大列宽补齐 `""` |
| **Excel 工作簿** | `.xlsx`, `.xlsm`, `.xls`, `.xlsb` | 纯 Rust `calamine` 流式单元格解析（避免 `XFD1048576` 稀疏空白格导致巨量分配）；保留 `A1` 绝对行列偏移；严格区分数值 `0` 与空单元格；自动规范化整数浮点尾缀（如 `100.0` -> `"100"`）与日期时间 |
| **OpenDocument** | `.ods` | 支持多 Sheet 工作表同名锁定、确定性内容重命名检测（唯一最佳重合度 `> 0.5`）、标签页顺序移动检测与并行比对 |

### 1.1 Excel / ODS 数据值比对说明

- **公式按缓存结果值比对**：`SheetSense` 读取工作簿内存储的公式缓存值（`<v>`），而非原始公式文本（`<f>`）。若两个单元格的公式写法不同但缓存计算结果相同（例如 `=1+1` 与 `=2` 缓存值均为 `2`），视为无差异；若未由 Excel 刷新缓存值，则以文件中保存的缓存值为准。
- **纯样式变更不计入数据差异**：边框、背景色、字体、列宽等视觉样式变动不会触发数据差异；纯空白格式化单元格在流式读取阶段自动忽略。
- **工作表级状态（`SheetStatus`）**：先锁定同名工作表，再对剩余非空工作表做唯一最佳内容重合度（`> 0.5`）重命名配对（同分歧义时保持确定性的 `Added` + `Deleted`），并独立追踪标签页顺序移动（`SheetDiffReport::is_moved()`）。

---

## 2. 命令行工具（CLI）完整参考

### 调用语法

```bash
# 标准双文件比对（`diff` 子命令可写可省）
sheetsense diff [OPTIONS] <OLD> <NEW>
sheetsense [OPTIONS] <OLD> <NEW>

# Git 外部 Diff 驱动协议（支持 7~9 参数常规/重命名模式及 1 参数未合并冲突提示）
sheetsense --git [OPTIONS] [--] <PATH> <OLD_FILE> <OLD_HEX> <OLD_MODE> <NEW_FILE> <NEW_HEX> <NEW_MODE>
```

### 参数一览表

| 参数 | 短选项 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `--output-format <FORMAT>` | `-f` | `ansi` | 输出格式：`ansi`、`html`、`html-fragment`（别名 `fragment`）、`md`（别名 `markdown`）、`json`、`csv`（别名 `highlighter`）、`tsv` |
| `--output <FILE>` | `-o` | 标准输出 | 将渲染结果写入指定文件路径 |
| `--delimiter <CHAR>` | `-d` | 自动嗅探 | 显式指定单字节输入分隔符（如 `,`、`;`、`\|`、`tab` / `\t`） |
| `--encoding <ENCODING>` | — | `auto` | 指定 CSV/TSV 输入编码：`auto`、`utf-8`、`utf-16le`、`utf-16be`、`gb18030`（别名 `gbk`、`gb2312`） |
| `--strict-encoding` | — | `false` | 遇到非法字节序列或 UTF-16 截断尾字节时立即以退出码 `2` 报错，而非替换为 `U+FFFD` |
| `--primary-key <COL>` | `-k` | 自动推断 | 显式指定主键列名（支持逗号分隔或重复传入；若列名为空/纯空白、缺失、重复歧义或同时被忽略，返回退出码 `2`） |
| `--ignore-column <COL>` | `-I` | 无 | 比对与索引时忽略指定列名（支持逗号分隔或重复传入；空/纯空白列名返回退出码 `2`） |
| `--header-mode <MODE>` | — | `auto` | 表头模式：`auto`（前 12 行自动探测 + 元数据前缀冻结）、`single`（单行表头）、`multi`（多行冻结表头）、`none`（无表头纯数据矩阵） |
| `--key-row <N>` | — | `0` | 显式指定存放列名的 0 基行号（配合 `single` 或 `multi` 使用） |
| `--frozen-rows <N>` | — | 自动 | 显式指定顶部冻结表头总行数（传入 `> 1` 时自动启用多行冻结比对） |
| `--meta-prefix <PREFIX>` | — | `"##"` | `--header-mode auto` 下识别连续元数据表头行的首列前缀（如 Luban 导表的 `##`；传 `""` 可禁用） |
| `--move-strategy <STRATEGY>` | — | `follow-target` | 移动展示策略：`follow-target`（别名 `follow`，跟随新表位置并排对比）或 `split-delete-insert`（别名 `split`，拆分为旧位置删除 + 新位置新增） |
| `--unordered` | — | `false` | 无序集合模式：忽略行与工作表顺序移动，仅关注增删改 |
| `--ignore-whitespace` | — | `false` | 忽略单元格与列名首尾空白字符 |
| `--ignore-case` | — | `false` | 忽略大小写差异 |
| `--epsilon <FLOAT>` | — | 无 | 数值比较容差（如 `--epsilon 1e-6`；精确保持 64 位/128 位大整数位宽精度） |
| `--context-rows <N>` | — | `1` | 折叠未修改行时，在差异行上下保留的上下文行数 |
| `--context-cols <N>` | — | `1`（折叠时） | 折叠未修改列时，在主键列与差异列左右保留的上下文列数 |
| `--all-rows` | — | `false` | 完整输出所有未修改行（禁用 `...` 行折叠） |
| `--all-cols` | — | `false` | 完整输出所有未修改列（禁用 `...` 列折叠） |
| `--sheet <NAME>` | — | 全部工作表 | 比对 Excel/ODS 时仅按需加载并比对指定名称的单个 Sheet |
| `--no-color` | — | `false` | 禁用 ANSI 颜色控制码（同时自动遵循非空环境变量 `NO_COLOR`） |
| `--exit-code` | — | `false` | 类 `git diff --exit-code`：无差异返回 `0`，存在差异返回 `1` |
| `--git` | — | `false` | 启用 Git External Diff Driver 模式 |

### 进程退出码约定

- `0`：正常执行完成（若开启 `--exit-code`，则表示完全无差异）。
- `1`：开启 `--exit-code` 且检测到行、列、表头、工作表（增删/重命名/重排）、移动或单元格差异。
- `2`：配置或参数错误（如 `-k` 主键不存在/重复）、编码错误、超出资源安全上限或损坏文件等运行时错误（错误信息输出至 `stderr`）。

---

## 3. Git External Diff Driver 深度集成

### 项目级配置

1. 在项目根目录的 `.gitattributes` 中声明需要交由 `sheetsense` 比对的扩展名：
   ```gitattributes
   *.csv   diff=sheetsense
   *.tsv   diff=sheetsense
   *.xlsx  diff=sheetsense
   *.xlsm  diff=sheetsense
   *.xls   diff=sheetsense
   *.xlsb  diff=sheetsense
   *.ods   diff=sheetsense
   ```
2. 在仓库内绑定驱动命令（推荐在末尾附上 `--`；即使未显式传入 `--`，`sheetsense --git` 也会严格保护以 `-` 开头的路径、6 位数字文件名、8/9 参数重命名目标如 `-o*` / `--output=*` 及 1 参数未合并冲突路径，绝不将 Git 位置参数误解析为 `-o/--output` 输出文件）：
   ```bash
   git config diff.sheetsense.command "sheetsense --git --ignore-whitespace --"
   ```
3. **配合 `--exit-code` 使用时的 Git 原生约定**：Git 默认把外部 diff 驱动的非零退出码视为驱动异常（返回 `128`）；若在 `diff.sheetsense.command` 中启用 `--exit-code`，请同步开启：
   ```bash
   git config diff.sheetsense.trustExitCode true
   ```

---

## 4. 输出格式与 Highlighter 符号说明

当使用 `-f csv` / `-f tsv` 或 SDK 的 `render_highlighter*()` 时，默认输出（`HighlighterOptions::default()`，`extended_markers: false`）严格遵循 **Daff 1.4 Highlighter 协议**，可直接交由 `daff 1.4.2 patch` 100% 无损回放：

| 标记符号 | 位置 | 含义说明 |
| :--- | :--- | :--- |
| `@:@` | 首行首列 | 双管理列坐标索引头（显式开启 `HighlighterOptions { always_include_index_row: true, .. }` 时输出，兼容 Coopy `--index` 行列坐标） |
| `!` | 表头上方首列 | 列结构变更行；对应列槽位标记 `+++`（新增列）、`---`（删除列）、`(old_name)`（重命名列）、`:`（移动列）、`:(old_name)`（移动且重命名列） |
| `@@` | 主表头行首列 | 主列名表头行（Primary Key Header Row） |
| `""`（空） | 副表头/数据行首列 | 未修改的上下文行或未修改的冻结副表头元数据行（如 Luban `##type`、`##desc`） |
| `+` | 副表头/数据行首列 | 原有未修改行在**新增列**中携带了单元格值（含空串 `""`），确保 `daff patch` 回放写入准确值而非 `"NULL"` |
| `+++` | 副表头/数据行首列 | 整行新增（仅存在于新表，含新增冻结副表头行） |
| `---` | 副表头/数据行首列 | 整行删除（仅存在于旧表，含删除冻结副表头行） |
| `->`（或 `-->`） | 副表头/数据行首列 | 行内存在单元格修改（含**移动且修改**的行，与 `daff 1.4.2` 一致以确保 `daff patch` 同时回放行移动与单元格修改）；修改单元格格式为 `旧值->新值`。若任意表头或单元格自身包含 `"->"`（例如 `"Lv1->Lv2"`），分隔符单遍自动升级为 `"-->"`（以此类推） |
| `:` | 副表头/数据行首列 | 该行相对于不动主干发生了跨位置移动（Row Move），且单元格内容未修改 |
| `...` | 行首或列槽位 | 被上下文折叠省略的连续未修改行或未修改列（折叠列时始终保留主键列；在存在 `+++` 行或移动列时自动关闭列折叠，并在 `context_cols == 0` 下锚定新增列以避免 `daff patch` 写入 `"NULL"`） |

### 4.1 SheetSense 扩展标记（人类可读视图 / `extended_markers: true`）

在终端 ANSI、HTML、Markdown 人类可读渲染中，以及当 SDK 显式传入 `HighlighterOptions { extended_markers: true, ..Default::default() }` 时，会使用更细粒度的 SheetSense 扩展行标记（该扩展标记面向人类阅读，不用于 `daff 1.4.2 patch`）：

| 扩展标记 | 含义说明 |
| :--- | :--- |
| `@` / `@+++` / `@---` / `@->` / `@+` | 多行冻结表头中的附加元数据行（未改、新增、删除、修改或新增列填充） |
| `:->`（或 `:-->`） | 既发生位置移动又包含单元格修改的数据行 |

---

## 5. Rust SDK 详细用法（`sheetsense`）

### 5.1 单表比对与自定义渲染选项

> **严格配置校验提示**：文件/字节入口（`diff_csv_*`、`diff_tsv_*`、`diff_excel_*`、`diff_paths`）均默认执行严格配置校验；对内存对象执行比对且配置了显式 `primary_keys` 或 `ignore_epsilon` 时，推荐使用可返回 `SheetSenseError::InvalidConfig(ConfigError)` 的 `try_diff_tables` / `try_diff_workbooks`（而非省略错误返回的 `diff_tables` / `diff_workbooks`）。

```rust
use sheetsense::{
    AnsiOptions, HeaderMode, HtmlOptions, MarkdownOptions, MoveDisplayStrategy, SheetSense,
    TextEncoding,
};

fn run_custom_diff(old_bytes: &[u8], new_bytes: &[u8]) -> Result<(), sheetsense::SheetSenseError> {
    let report = SheetSense::builder()
        .primary_keys(["id"])
        .ignored_columns(["updated_at"])
        .header_mode(HeaderMode::Auto {
            meta_prefix: Some("##".to_string()),
        })
        .move_strategy(MoveDisplayStrategy::FollowTarget)
        .ignore_whitespace(true)
        .ignore_epsilon(Some(1e-6))
        .context_rows(2)
        .context_cols(1)
        .encoding(TextEncoding::Auto)
        .strict_encoding(true)
        .diff_csv_bytes(old_bytes, new_bytes)?;

    // 1. 自定义终端 ANSI 渲染参数
    let ansi = report.render_ansi_with_options(&AnsiOptions {
        color: true,
        min_col_width: 3,
        max_col_width: 48,
        max_total_width: 140,
    });
    println!("{ansi}");

    // 2. 自定义 HTML 渲染参数（支持独立页面或可嵌入 <table> 片段）
    let html_fragment = report.render_html_fragment_with_options(&HtmlOptions {
        title: "道具表变更详情".to_string(),
        inline_diff: true,          // 启用单元格内字符级 <del>/<ins> 高亮
        visualize_whitespace: true, // 空白差异显示为 ␣ / ⇥ / ␍ / ↵
    });
    println!("HTML length: {}", html_fragment.len());

    // 3. 带统计摘要的 Markdown 表格
    let md = report.render_markdown_with_options(&MarkdownOptions {
        include_summary: true,
    });
    println!("{md}");

    Ok(())
}
```

### 5.2 多 Sheet Excel 工作簿比对

开启默认 `rayon` feature 时，`SheetSense::builder().diff_excel_bytes(...)` / `diff_excel_files(...)` 会自动执行工作表同名锁定、内容重命名配对、顺序移动检测及并行比对：

```rust
use sheetsense::{SheetSense, SheetStatus};

fn diff_workbooks(
    old_xlsx: Option<&[u8]>,
    new_xlsx: Option<&[u8]>,
) -> Result<(), sheetsense::SheetSenseError> {
    let wb = SheetSense::builder().diff_excel_bytes(old_xlsx, new_xlsx)?;

    println!(
        "工作簿是否有变更: {}, 修改: {}, 重命名: {}, 顺序移动: {}",
        wb.has_changes(),
        wb.summary().modified_sheets,
        wb.summary().renamed_sheets,
        wb.summary().moved_sheets,
    );

    for sheet in wb.sheets() {
        match sheet.status() {
            SheetStatus::Unchanged if !sheet.is_moved() => {}
            SheetStatus::Unchanged | SheetStatus::Empty => {
                if sheet.is_moved() {
                    println!("工作表位置移动: {}", sheet.name());
                }
            }
            SheetStatus::Added => println!("新增工作表: {}", sheet.name()),
            SheetStatus::Deleted => println!("删除工作表: {}", sheet.name()),
            SheetStatus::Modified => println!("修改工作表: {}", sheet.name()),
            SheetStatus::Renamed => {
                println!(
                    "重命名工作表: {:?} -> {:?}",
                    sheet.old_name(),
                    sheet.new_name()
                );
            }
        }
    }

    let _full_html = wb.render_html_page();
    Ok(())
}
```

---

## 6. WebAssembly 与纯内存零拷贝接入

### 6.1 浏览器全功能 WASM 接入（支持本地解析 `.xlsx` / `.xls` / `.xlsb` / `.ods` / `.csv`）

高层门面库 `sheetsense`（包含 `sheetsense-io` 全格式 Excel/CSV 流式解析与 `sheetsense-render` 多格式渲染器）只需关闭默认的 `rayon` 多线程特性，即可零改动编译至 `wasm32-unknown-unknown`（完整线上工程参见 [SheetSense Playground](https://oslo254804746.github.io/sheetsense-demo/) 与 [sheetsense-demo](https://github.com/oslo254804746/sheetsense-demo)）：

```toml
[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
sheetsense = { version = "0.1", default-features = false, features = ["serde"] }
wasm-bindgen = "0.2"
```

```rust,ignore
use sheetsense::SheetSense;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub fn diff_excel_to_html(old_xlsx: &[u8], new_xlsx: &[u8]) -> Result<String, JsValue> {
    let report = SheetSense::builder()
        .diff_excel_bytes(Some(old_xlsx), Some(new_xlsx))
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    Ok(report.render_html_fragment())
}
```

### 6.2 自定义内存矩阵零拷贝接入（`sheetsense-core`）

如果你已有自己的内存表格结构（如 Polars / Arrow 封装或前端 WASM 内存矩阵），只需为你的类型实现 3 个方法的 `TableView` trait 即可直接调用核心引擎，无需转换为 `DenseTable`：

```rust
use sheetsense_core::{compare_tables, CompareOptions, TableView};

struct MyMatrix<'a> {
    cols: usize,
    rows: &'a [&'a [&'a str]],
}

impl TableView for MyMatrix<'_> {
    fn width(&self) -> usize {
        self.cols
    }

    fn height(&self) -> usize {
        self.rows.len()
    }

    fn cell(&self, col: usize, row: usize) -> Option<&str> {
        self.rows.get(row).and_then(|r| r.get(col)).copied()
    }
}

fn diff_zero_copy() {
    let left = MyMatrix {
        cols: 2,
        rows: &[&["id", "val"], &["1", "100"]],
    };
    let right = MyMatrix {
        cols: 2,
        rows: &[&["id", "val"], &["1", "120"]],
    };

    let out = compare_tables(&left, &right, &CompareOptions::default());
    assert_eq!(out.structured.summary.modified_cells, 1);
}
```
