# SheetSense

[![CI](https://github.com/oslo254804746/sheetsense/actions/workflows/ci.yml/badge.svg?branch=dev)](https://github.com/oslo254804746/sheetsense/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/rust-1.80%2B-orange.svg)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**SheetSense** 是一个纯 Rust 编写的高性能智能表格（`CSV` / `TSV` / 全格式 `Excel` & `ODS`）结构化差异比对 SDK 与命令行工具。

与基于文本行的传统 `diff` 不同，SheetSense 在二维表格语义层执行**四阶段行列联合对齐**。面对插删行、插删列、列重命名、重复列名、游戏配置表（Luban `##` 多行冻结表头）以及整块行/列跨区移动时，仅精准高亮真正发生变化的单元格，彻底消除整片错位标红噪音。

- 📘 **详细使用指南与 SDK 手册**：[docs/usage.md](docs/usage.md)
- 📐 **架构与四阶段对齐算法规格书**：[docs/sheetsense-spec.md](docs/sheetsense-spec.md)

---

## 核心特性

### 1. 四阶段智能对齐内核（`sheetsense-core`）
- **零 IO 纯内存算法**：核心库不依赖 `std::fs`，可直接编译至 `wasm32-unknown-unknown` 或嵌入任意服务端；所有越界访问安全返回 `Option`，库代码零 `unwrap()`。
- **两级列对齐**：优先锁定全局唯一同名列锚点；在不动锚点间隙（Gap）内，支持重复列名（如多个 `"备注"`）、空表头列（`""`）按相对顺序配对，以及基于数据重合度（`> 0.5`）的**列重命名**自动识别。
- **多行元数据表头冻结**：原生支持游戏导表（如 Luban `##var` / `##type` / `##desc`）自动探测与冻结原地比对，不污染数据区索引。
- **自适应 31 子集唯一键索引 + 4 趟邻域传播**：自动选取高基数列构建最多 31 轮复合键索引（带 `f64` 冲突率质量门控），即使首列 ID 被修改，仍可通过其余列组合精准锁定同一行；配合四趟正反向传播对齐重复行与空分隔行。
- **最小块移动检测（`Mover`）+ Stationary-Barrier 归并**：支持 `FollowTarget`（默认跟随目标位置并排对比，且修复移动行跨越删除行导致删除行提前漂移的问题）与 `SplitDeleteInsert`（保持左右物理行号严格单调）双策略。
- **极致性能**：基于连续 UTF-8 内存池 `DenseTable`，`20,000 × 80`（160 万单元格）全内存结构化比对仅需 **~15 ms**（`--release`）。

### 2. 多源编码自愈与全格式 Excel 解析（`sheetsense-io`）
- **自动编码嗅探**：`UTF-8 BOM` -> `UTF-16 LE/BE BOM` -> 严格 `UTF-8` -> 中文 Windows 导出 `GB18030` / `GBK` 无损解码兜底。
- **CSV / TSV 容错解析**：引号状态机感知的分隔符自动嗅探（`,`, `\t`, `;`, `|`），锯齿行（Jagged Rows）自动按全表最大列宽安全补齐，绝不静默丢列。
- **纯 Rust Excel 全格式支持**：基于 `calamine` 原生解析 `.xlsx`、`.xlsm`、`.xls`、`.xlsb`、`.ods`，保留 `A1` 绝对偏移，严格区分数值 `0` 与空单元格。

### 3. 人性化多格式渲染引擎（`sheetsense-render`）
- **ANSI 终端彩色表格**：采用 $\mu + 2\sigma$ 智能列宽分配与 `unicode-width` 中日韩宽字符视觉对齐，彻底告别中文表格竖线错位；超宽表自动切换紧凑流式卡片视图。
- **HTML 独立网页与嵌入片段**：内置吸顶冻结表头（Sticky Header）、严格 HTML 转义防 XSS、首尾空白差异 `␣` 可视化，以及基于 `similar` 的修改单元格内部字符级 `<del>` / `<ins>` 高亮。
- **Daff Highlighter（CSV / TSV）**：完整兼容 `@:@`、`!`、`@@`、`+++`、`---`、`:`、`...` 规范，并支持动态箭头防冲突升级（单元格含 `"->"` 时自动升级为 `"-->"`）。
- **Markdown & JSON**：适配 GitHub PR / GitLab MR 评论的管道符安全转义 Markdown 表格，以及完整 `StructuredDiff` JSON AST 输出。

---

## Workspace 架构

```text
sheetsense/
├── crates/
│   ├── sheetsense-core/    # 零 IO 四阶段对齐算法、Mover、Stationary-Barrier、StructuredDiff & SideBySideGrid
│   ├── sheetsense-io/      # UTF-8/UTF-16/GB18030 自动编码探测、CSV/TSV 与 calamine Excel/ODS 解析
│   ├── sheetsense-render/  # Highlighter、CJK 对齐 ANSI 终端、HTML、Markdown 与 JSON 渲染器
│   ├── sheetsense/         # 高层流式 Builder SDK 与 Rayon 多 Sheet 工作簿并行编排门面库
│   └── sheetsense-cli/     # `sheetsense` 命令行工具及 `--git` Git External Diff Driver
├── docs/
│   ├── usage.md            # CLI 参数全集、Git 集成与 Rust SDK 详细使用手册
│   └── sheetsense-spec.md  # 核心架构与四阶段算法技术规格书
└── tests/
    └── golden/             # Golden 基准测试数据集
```

---

## 安装与构建

环境要求：**Rust 1.80+**（纯 Rust 编译，无需安装任何 C/C++ 库或外部二进制依赖）。

```bash
# 克隆仓库并安装命令行工具
git clone -b dev https://github.com/oslo254804746/sheetsense.git
cd sheetsense
cargo install --path crates/sheetsense-cli

# 查看版本与帮助
sheetsense --version
sheetsense --help
```

在已有 Rust 项目中作为 SDK 引入：

```toml
[dependencies]
sheetsense = { git = "https://github.com/oslo254804746/sheetsense.git", branch = "dev" }
```

> 若在 `wasm32-unknown-unknown` 等纯内存环境只需核心对齐算法，可单独引入 `sheetsense-core`：
> ```toml
> [dependencies]
> sheetsense-core = { git = "https://github.com/oslo254804746/sheetsense.git", branch = "dev" }
> ```

---

## 快速上手（CLI）

### 1. 基础文件比对（CSV / TSV / Excel / ODS）

```bash
# 默认在终端输出中日韩对齐的彩色 ANSI 表格（`diff` 子命令可省略）
sheetsense diff old.csv new.csv
sheetsense old.xlsx new.xlsx

# 仅比对多 Sheet Excel 工作簿中的指定工作表
sheetsense diff old.xlsx new.xlsx --sheet "道具配置表"

# 导出带吸顶表头与行内字符级高亮的独立 HTML 报告
sheetsense diff old.xlsx new.xlsx -f html -o diff_report.html

# 输出适合贴入 GitHub PR / GitLab MR 评论的 Markdown 表格
sheetsense diff old.csv new.csv -f md

# 输出 Daff Highlighter CSV 或结构化 JSON AST
sheetsense diff old.csv new.csv -f csv -o diff_highlighter.csv
sheetsense diff old.csv new.csv -f json -o diff.json
```

### 2. 表头、主键、容差与移动策略控制

```bash
# 指定复合主键列，并忽略时间戳与备注列
sheetsense diff old.csv new.csv -k id,region --ignore-column updated_at,remark

# Luban 等多行元数据导表（默认已开启 `--meta-prefix "##"` 自动冻结）
sheetsense diff items_old.csv items_new.csv --header-mode auto --meta-prefix "##"

# 显式指定第 0 行为列名行、冻结前 3 行为表头区
sheetsense diff items_old.csv items_new.csv --header-mode multi --key-row 0 --frozen-rows 3

# 忽略首尾空白、忽略大小写、设置浮点数数值比对容差 epsilon
sheetsense diff old.csv new.csv --ignore-whitespace --ignore-case --epsilon 1e-6

# 切换移动行展示策略：`follow-target`（默认跟随新位置）或 `split-delete-insert`（拆分为旧删+新插）
sheetsense diff old.csv new.csv --move-strategy split-delete-insert

# 展开全部未修改上下文行/列（不折叠为 `...`），并在有差异时返回退出码 1（适合 CI 门禁）
sheetsense diff old.csv new.csv --all-rows --all-cols --exit-code
```

### 3. 集成 Git External Diff Driver（`git diff` 直接看表格差异！）

只需两步，即可让 `git diff` / `git log -p` / `git show` 自动调用 `sheetsense` 渲染 `.csv`、`.tsv`、`.xlsx`、`.xls`、`.ods` 变更：

1. 在仓库根目录创建或编辑 `.gitattributes`：
   ```gitattributes
   *.csv   diff=sheetsense
   *.tsv   diff=sheetsense
   *.xlsx  diff=sheetsense
   *.xlsm  diff=sheetsense
   *.xls   diff=sheetsense
   *.xlsb  diff=sheetsense
   *.ods   diff=sheetsense
   ```
2. 配置 Git diff 驱动（加 `--global` 可全局生效）：
   ```bash
   git config diff.sheetsense.command "sheetsense --git"
   ```
3. 现在直接运行 `git diff` 即可查看结构化表格差异（若偶尔想看原始文本 diff，可使用 `git diff --no-ext-diff`）。

---

## 快速上手（Rust SDK）

### 1. CSV / TSV 比对与多格式渲染

```rust
use sheetsense::{HeaderMode, MoveDisplayStrategy, SheetSense};

fn main() -> Result<(), sheetsense::SheetSenseError> {
    let old_csv = b"##var,id,name,atk\n##type,int,string,int\n,101,Iron Sword,50\n,102,Shield,20\n";
    let new_csv = b"##var,id,name,atk\n##type,int,string,int\n,101,Iron Sword,65\n,103,Bow,45\n";

    let report = SheetSense::builder()
        .header_mode(HeaderMode::Auto {
            meta_prefix: Some("##".to_string()),
        })
        .move_strategy(MoveDisplayStrategy::FollowTarget)
        .ignore_whitespace(true)
        .diff_csv_bytes(old_csv, new_csv)?;

    if report.has_changes() {
        println!("{}", report.render_ansi());
        let _html = report.render_html_page();
        let _markdown = report.render_markdown();
        let _json = report.render_json_pretty()?;
    }
    Ok(())
}
```

### 2. 多 Sheet Excel 工作簿并行比对与并排双栏网格（`SideBySideGrid`）

```rust
use sheetsense::{MoveDisplayStrategy, SheetSense};

fn inspect_workbooks(
    old_xlsx: Option<&[u8]>, // None 表示新增整个 Excel 文件
    new_xlsx: Option<&[u8]>, // None 表示删除整个 Excel 文件
) -> Result<(), sheetsense::SheetSenseError> {
    let wb_report = SheetSense::builder()
        .move_strategy(MoveDisplayStrategy::FollowTarget)
        .diff_excel_bytes(old_xlsx, new_xlsx)?;

    for sheet in wb_report.sheets() {
        if !sheet.has_changes() {
            continue;
        }
        let grid = sheet.side_by_side();
        let left_cells = grid.left_sparse();   // HashMap<(u32, u32), String>
        let right_cells = grid.right_sparse(); // HashMap<(u32, u32), String>

        // diff_cells() 按严格优先级合并：Deleted ("d") > Added ("a") > Modified ("m")
        for &(u_row, u_col, op) in grid.diff_cells() {
            println!(
                "[{}] ({}, {}) op={} old={:?} new={:?}",
                sheet.name(),
                u_row,
                u_col,
                op.as_code(),
                left_cells.get(&(u_row as u32, u_col as u32)),
                right_cells.get(&(u_row as u32, u_col as u32)),
            );
        }
    }
    Ok(())
}
```

更多高级用法（自定义零拷贝 `TableView`、渲染参数定制、Highlighter 符号字典与完整 CLI 参数说明）请参阅 **[docs/usage.md](docs/usage.md)**。

---

## 开发与测试

```bash
# 运行全部单元测试与 Stage 1 ~ Stage 4 Golden 集成测试
cargo test --workspace

# 运行 Release 模式测试（含 20,000 × 80 < 50ms 性能门禁）
cargo test --workspace --release

# 代码格式与严格 Clippy 静态检查（零警告、非测试代码零 unwrap）
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

---

## License

MIT License. See [LICENSE](LICENSE) for details.