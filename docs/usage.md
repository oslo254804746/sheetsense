# SheetSense 使用指南与 SDK 集成手册

本文档提供 `SheetSense` 命令行工具（`sheetsense-cli`）、Git 外部差异驱动集成、Rust 高层门面 SDK（`sheetsense`）以及零 IO 内核（`sheetsense-core`）的完整用法参考。

---

## 目录

1. [支持的文件格式与字符编码](#1-支持的文件格式与字符编码)
2. [命令行工具（CLI）完整参考](#2-命令行工具cli完整参考)
3. [Git External Diff Driver 深度集成](#3-git-external-diff-driver-深度集成)
4. [输出格式与 Highlighter 符号说明](#4-输出格式与-highlighter-符号说明)
5. [Rust SDK 详细用法（`sheetsense`）](#5-rust-sdk-详细用法sheetsense)
6. [纯内存 / WASM 零拷贝接入（`sheetsense-core`）](#6-纯内存--wasm-零拷贝接入sheetsense-core)

---

## 1. 支持的文件格式与字符编码

| 类别 | 扩展名 / 格式 | 解析特性说明 |
| :--- | :--- | :--- |
| **分隔符文本表** | `.csv`, `.tsv`（及 `;` / `\|` 分隔文本） | 自动探测 `UTF-8`、`UTF-8 BOM`、`UTF-16 LE/BE BOM`、`GB18030`（兼容 `GBK`/`GB2312`）；引号感知分隔符自动嗅探；锯齿行自动按最大列宽补齐空串 `""` |
| **Excel 工作簿** | `.xlsx`, `.xlsm`, `.xls`, `.xlsb` | 纯 Rust `calamine` 内存解析；保留 `A1` 绝对行列偏移；严格区分数值 `0` 与空单元格；自动过滤整数浮点尾缀（如 `100.0` -> `"100"`）并格式化日期时间 |
| **OpenDocument** | `.ods` | 支持多 Sheet 工作表自动对齐、重命名检测与并行比对 |

---

## 2. 命令行工具（CLI）完整参考

### 调用语法

```bash
# 标准双文件比对（`diff` 子命令可写可省）
sheetsense diff [OPTIONS] <OLD> <NEW>
sheetsense [OPTIONS] <OLD> <NEW>

# Git 外部 Diff 驱动协议（由 Git 自动传入 7 个位置参数）
sheetsense --git [OPTIONS] <PATH> <OLD_FILE> <OLD_HEX> <OLD_MODE> <NEW_FILE> <NEW_HEX> <NEW_MODE>
```

### 参数一览表

| 参数 | 短选项 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `--output-format <FORMAT>` | `-f` | `ansi` | 输出格式：`ansi`、`html`、`html-fragment`（别名 `fragment`）、`md`（别名 `markdown`）、`json`、`csv`（别名 `highlighter`）、`tsv` |
| `--output <FILE>` | `-o` | 标准输出 | 将渲染结果写入指定文件路径 |
| `--primary-key <COL>` | `-k` | 自动推断 | 显式指定主键列名（支持逗号分隔 `-k id,region` 或多次传入 `-k id -k region`） |
| `--ignore-column <COL>` | — | 无 | 比对与索引时忽略指定列名（支持逗号分隔或重复传入） |
| `--header-mode <MODE>` | — | `auto` | 表头模式：`auto`（前 5 行自动探测 + 元数据前缀冻结）、`single`（单行表头）、`multi`（多行冻结表头）、`none`（无表头纯数据矩阵） |
| `--key-row <N>` | — | `0` | 显式指定存放列名的 0 基行号（配合 `single` 或 `multi` 使用） |
| `--frozen-rows <N>` | — | 自动 | 显式指定顶部冻结表头总行数（传入 `> 1` 时自动启用多行冻结比对） |
| `--meta-prefix <PREFIX>` | — | `"##"` | `--header-mode auto` 下识别连续元数据表头行的首列前缀（如 Luban 导表的 `##`；传 `""` 可禁用） |
| `--move-strategy <STRATEGY>` | — | `follow-target` | 移动展示策略：`follow-target`（别名 `follow`，跟随新表位置并排对比）或 `split-delete-insert`（别名 `split`，拆分为旧位置删除 + 新位置新增） |
| `--unordered` | — | `false` | 无序集合模式：忽略行顺序移动，仅关注增删改 |
| `--ignore-whitespace` | — | `false` | 忽略单元格与列名首尾空白字符 |
| `--ignore-case` | — | `false` | 忽略 ASCII 与 Unicode 大小写差异 |
| `--epsilon <FLOAT>` | — | 无 | 数值比较浮点容差（如 `--epsilon 1e-6`，当 `\|a - b\| <= epsilon` 时视为相等） |
| `--context-rows <N>` | — | `1` | 折叠未修改行时，在差异行上下保留的上下文行数 |
| `--context-cols <N>` | — | `1`（折叠时） | 折叠未修改列时，在差异列左右保留的上下文列数 |
| `--all-rows` | — | `false` | 完整输出所有未修改行（禁用 `...` 行折叠） |
| `--all-cols` | — | `false` | 完整输出所有未修改列（禁用 `...` 列折叠） |
| `--sheet <NAME>` | — | 全部工作表 | 比对 Excel/ODS 工作簿时仅比对指定名称的单个 Sheet |
| `--no-color` | — | `false` | 禁用 ANSI 颜色控制码（同时自动遵循非空环境变量 `NO_COLOR`） |
| `--exit-code` | — | `false` | 类 `git diff --exit-code`：无差异返回 `0`，存在差异返回 `1` |
| `--git` | — | `false` | 启用 7 参数 Git External Diff Driver 模式 |

### 进程退出码约定

- `0`：正常执行完成（若开启 `--exit-code`，则表示两表完全无差异）。
- `1`：开启 `--exit-code` 且检测到行、列、表头、移动或单元格差异。
- `2`：命令行参数错误、文件读取失败或损坏的 Excel 字节流等运行时错误（错误信息输出至 `stderr`）。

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
2. 在仓库内绑定驱动命令（可附带任意 CLI 选项，例如 `--ignore-whitespace`）：
   ```bash
   git config diff.sheetsense.command "sheetsense --git --ignore-whitespace"
   ```

### 全局配置（对本机所有 Git 仓库生效）

```bash
git config --global diff.sheetsense.command "sheetsense --git"
mkdir -p ~/.config/git
cat >> ~/.config/git/attributes << 'EOF'
*.csv   diff=sheetsense
*.tsv   diff=sheetsense
*.xlsx  diff=sheetsense
*.xlsm  diff=sheetsense
*.xls   diff=sheetsense
*.xlsb  diff=sheetsense
*.ods   diff=sheetsense
EOF
```

> **提示**：当某文件在提交中是**全新添加**或**彻底删除**时，Git 会向 `--git` 传入 `/dev/null`（Linux/macOS）或 `NUL`（Windows），并把临时文件放在无扩展名路径下；`sheetsense --git` 会自动根据第一个参数 `<PATH>` 识别真实扩展名（如 `.xlsx`），优雅渲染整表新增或整表删除报告。

---

## 4. 输出格式与 Highlighter 符号说明

当使用 `-f csv` / `-f tsv` 或 SDK 的 `render_highlighter*()` 时，首列与表头标记行遵循 Daff Highlighter 标准语义：

| 标记符号 | 含义说明 |
| :--- | :--- |
| `@:@` | 列结构变更说明行的行首标记（配合列槽位中的 `+++` 新增列、`---` 删除列、`(old_name)` 重命名列、`>` 移动列） |
| `!` | 表头元数据行存在修改（如列名重命名或 Luban `##type` / `##desc` 变更） |
| `@@` | 主列名表头行（Header Row） |
| `+++` | 整行新增（仅存在于新表） |
| `---` | 整行删除（仅存在于旧表） |
| `->`（或 `-->`） | 行内存在单元格修改；修改单元格格式为 `旧值->新值`。**防冲突机制**：若原表任意单元格自身包含 `"->"`（例如技能描述 `"Lv1->Lv2"`），全表分隔符自动升级为 `"-->"`（以此类推），确保下游解析零歧义！ |
| `:` | 该行相对于不动主干发生了跨位置移动（Row Move），但单元格内容未修改 |
| `>:->` | 该行既发生了位置移动，同时内部单元格也有修改 |
| `...` | 被上下文折叠省略的连续未修改行或未修改列 |

---

## 5. Rust SDK 详细用法（`sheetsense`）

### 5.1 单表比对与自定义渲染选项

```rust
use sheetsense::{
    AnsiOptions, HeaderMode, HtmlOptions, MarkdownOptions, MoveDisplayStrategy, SheetSense,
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
        .context_rows(Some(2))
        .diff_csv_bytes(old_bytes, new_bytes)?;

    // 1. 自定义终端 ANSI 渲染参数
    let ansi = report.render_ansi_with_options(&AnsiOptions {
        use_color: true,
        max_total_width: 140,
        context_rows: Some(2),
        context_cols: None,
        ..AnsiOptions::default()
    });
    println!("{ansi}");

    // 2. 自定义 HTML 渲染参数（支持独立页面或可嵌入 <table> 片段）
    let html_fragment = report.render_html_fragment_with_options(&HtmlOptions {
        title: "道具表变更详情".to_string(),
        inline_diff: true,            // 启用单元格内字符级 <del>/<ins> 高亮
        visualize_whitespace: true,   // 首尾空白差异显示为 ␣
        context_rows: Some(3),
        context_cols: None,
    });
    println!("HTML length: {}", html_fragment.len());

    // 3. 带统计摘要的 Markdown 表格
    let md = report.render_markdown_with_options(&MarkdownOptions {
        include_summary: true,
        context_rows: Some(2),
        context_cols: None,
    });
    println!("{md}");

    Ok(())
}
```

### 5.2 多 Sheet Excel 工作簿比对

`WorkbookDiffer` 默认在开启 `rayon` feature 时对多个配对工作表执行并行比对，并自动识别同名工作表、内容重命名工作表（如 `"Sheet1"` 改名为 `"Items"`）以及工作表顺序移动：

```rust
use sheetsense::{SheetSense, SheetStatus};

fn diff_workbooks(
    old_xlsx: Option<&[u8]>,
    new_xlsx: Option<&[u8]>,
) -> Result<(), sheetsense::SheetSenseError> {
    let wb = SheetSense::builder()
        .for_workbook()
        .diff_excel_bytes(old_xlsx, new_xlsx)?;

    println!(
        "工作簿是否有变更: {}, 修改工作表数: {}",
        wb.has_changes(),
        wb.summary().modified_sheets
    );

    for sheet in wb.sheets() {
        match sheet.status() {
            SheetStatus::Unchanged => {}
            SheetStatus::Added => println!("新增工作表: {}", sheet.name()),
            SheetStatus::Deleted => println!("删除工作表: {}", sheet.name()),
            SheetStatus::Modified => println!("修改工作表: {}", sheet.name()),
            SheetStatus::Renamed { old_name, new_name } => {
                println!("重命名工作表: {old_name} -> {new_name}");
            }
        }
    }

    // 也可直接输出整合所有变更工作表的 HTML / ANSI / Markdown / JSON 报告
    let _full_html = wb.render_html_page();
    Ok(())
}
```

---

## 6. 纯内存 / WASM 零拷贝接入（`sheetsense-core`）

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
