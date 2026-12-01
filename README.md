# SheetSense

[![CI](https://github.com/oslo254804746/sheetsense/actions/workflows/ci.yml/badge.svg)](https://github.com/oslo254804746/sheetsense/actions/workflows/ci.yml)
[![Playground](https://img.shields.io/badge/Playground-WASM%20在线体验-0f766e?logo=webassembly&logoColor=white)](https://oslo254804746.github.io/sheetsense-demo/)
[![Crates.io](https://img.shields.io/crates/v/sheetsense.svg)](https://crates.io/crates/sheetsense)
[![Docs.rs](https://docs.rs/sheetsense/badge.svg)](https://docs.rs/sheetsense)
[![Rust](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**SheetSense** 是一个纯 Rust 编写的高性能智能表格（`CSV` / `TSV` / 全格式 `Excel` & `ODS`）结构化差异比对 SDK 与命令行工具。

与基于文本行的传统 `diff` 不同，SheetSense 在二维表格语义层执行**四阶段行列联合对齐**。面对插删行、插删列、列重命名、重复列名、游戏配置表（Luban `##` 多行冻结表头）、工作表重命名/重排以及整块行/列跨区移动时，仅精准高亮真正发生变化的单元格，彻底消除整片错位标红噪音。

- 🌐 **在线交互工作台（WASM Playground）**：**[https://oslo254804746.github.io/sheetsense-demo/](https://oslo254804746.github.io/sheetsense-demo/)**（[示例源码仓库](https://github.com/oslo254804746/sheetsense-demo)）
- 📘 **详细使用指南与 SDK 手册**：[docs/usage.md](https://github.com/oslo254804746/sheetsense/blob/main/docs/usage.md)
- 📐 **架构与四阶段对齐算法规格书**：[docs/sheetsense-spec.md](https://github.com/oslo254804746/sheetsense/blob/main/docs/sheetsense-spec.md)

---

## 在线交互工作台与效果预览（WASM Playground）

无需安装任何本地环境，直接打开 **[SheetSense Playground](https://oslo254804746.github.io/sheetsense-demo/)** 即可拖拽两个 `.xlsx` / `.xls` / `.xlsb` / `.ods` / `.csv` / `.tsv` 文件体验毫秒级结构化比对（100% 在浏览器本地 Web Worker + WebAssembly 线性内存中完成解析与对齐，**敏感业务表格零上传**）。

### 1. 合并差异视图（多 Sheet 重命名配对 + Luban 多行冻结表头 + 列重命名 + 字符级高亮）

![SheetSense Playground — 合并差异视图](docs/assets/playground-unified.png)

### 2. 双栏并排同步视图（`SideBySideGrid` 左右物理坐标对照 + 跨区移动追踪）

![SheetSense Playground — 双栏并排视图](docs/assets/playground-split.png)

### 3. 实时参数调优与深色主题（显式主键 `-k` / 忽略列 `-I` / 浮点容差 `ε` / 空白符 `␣` 可视化）

![SheetSense Playground — 参数调优与深色主题](docs/assets/playground-params-dark.png)

---

## 核心特性

### 1. 四阶段智能对齐内核（`sheetsense-core`）
- **零 IO 纯内存算法**：核心库不依赖 `std::fs`，可直接编译至 `wasm32-unknown-unknown` 或嵌入任意服务端；所有越界访问安全返回 `Option`，内置容量溢出与内存预算防护，库代码零 `unwrap()`。
- **两级列对齐**：优先锁定全局唯一同名列锚点；在不动锚点间隙（Gap）内，支持重复列名（如多个 `"备注"`）、空表头列（`""`）按相对顺序配对，以及基于数据重合度（`> 0.5`，支持数值 `epsilon` 容差）的**列重命名**自动识别。
- **多行元数据表头冻结**：前 12 行自适应表头扫描（自动跳过标题/说明横幅），原生支持游戏导表（如 Luban `##var` / `##type` / `##desc`）冻结原地比对，不污染数据区索引。
- **自适应 31 子集唯一键索引 + 增广路容差配对 + 4 趟邻域传播**：自动选取高基数列构建最多 31 轮复合键索引（含全列唯一行兜底），显式 `-k` 主键严格校验非空、存在性与唯一性（SDK 推荐调用 `try_diff_tables` / `try_diff_workbooks` 获取 `ConfigError`，永不静默回退至启发式对齐）；高精度十进制/科学计数法精确比较。
- **精确块最小移动检测（`Mover` DP + LIS）+ Stationary-Barrier 归并**：支持 `FollowTarget`（默认跟随目标位置并排对比，修复移动行跨越删除行导致删除行漂移问题）与 `SplitDeleteInsert`（保持左右物理行号严格单调）双策略。
- **极致性能**：基于连续 UTF-8 内存池 `DenseTable`，`20,000 × 80`（160 万单元格）全内存结构化比对仅需 **~15 ms**（`--release`）。

### 2. 多源编码自愈与流式 Excel 解析（`sheetsense-io`）
- **自动编码探测与严格模式**：`UTF-8 BOM` -> `UTF-16 LE/BE BOM` -> 严格 `UTF-8` -> `GB18030` / `GBK` 无损兜底，同时支持 `--encoding` 显式指定与 `--strict-encoding` 损坏字节拦截。
- **CSV / TSV 安全解析**：与 RFC 4180 解析器严格一致的引号感知分隔符嗅探（`,`, `\t`, `;`, `|`）及 `-d` / `--delimiter` 显式覆盖；锯齿行流式校验矩形上限后安全补齐。
- **纯 Rust Excel 流式值级解析**：基于 `calamine` 解析 `.xlsx`、`.xlsm`、`.xls`、`.xlsb`、`.ods`；打开前执行容器/共享字符串表/流式维度安全预检与非空边界扫描（防御 `XFD1048576` 稀疏超大空白区与畸形 OLE2/ZIP 炸弹），`--sheet` 按需只读目标工作表；比对工作簿保存的**公式缓存计算值**（`<v>`）与规范化数据值。

### 3. 人性化多格式渲染引擎（`sheetsense-render`）
- **ANSI 终端彩色表格**：采用 $\mu + 2\sigma$ 智能列宽分配与 `unicode-width` 中日韩宽字符/Emoji 精确视觉宽度对齐（剥离控制序列与 Unicode Bidi 方向覆盖符）；超宽表自动切换紧凑流式卡片视图并严格遵守总宽度预算。
- **HTML 独立网页与嵌入片段**：内置吸顶冻结表头（Sticky Header）、严格 HTML 转义与控制符/Bidi 覆盖符防护、裸 `\r`（`␍`）/零宽字符（`[U+XXXX]`）与 Unicode 空白可视化，以及字符级 `<del>` / `<ins>` 高亮。
- **Daff Highlighter（CSV / TSV）**：默认输出（`HighlighterOptions::default()`，`extended_markers: false`）与 `daff 1.4.2 patch` 100% 无损兼容，支持 `!`、`@@`、`+`（新增列填充含空串）、`+++`、`---`、`->`/`-->`（含移动且修改行，单遍动态升级防冲突箭头）、`:`、`...`（在 `+++` 行或移动列上自动禁用列折叠以保证无损回放）及可选双管理列 `@:@` 坐标模式；同时通过 `HighlighterOptions { extended_markers: true, .. }`（及 ANSI/HTML/Markdown 人类可读视图）提供 `@`/`@+++`/`@---`/`@->`/`@+` 副表头标记与 `:->` 移动修改扩展标记。
- **Markdown & JSON**：对管道符、HTML 实体/标签、控制符/Bidi 及内联强调语法做完整字面转义的 GFM 表格，以及结构化 JSON 输出。

---

## Workspace 架构

```text
sheetsense/
├── crates/
│   ├── sheetsense-core/    # 零 IO 四阶段对齐算法、Mover、Stationary-Barrier、StructuredDiff & SideBySideGrid
│   ├── sheetsense-io/      # UTF-8/UTF-16/GB18030 编码解析、CSV/TSV 与 calamine 流式 Excel/ODS 解析
│   ├── sheetsense-render/  # Highlighter、CJK 对齐 ANSI 终端、HTML、Markdown 与 JSON 渲染器
│   ├── sheetsense/         # 高层流式 Builder SDK 与多 Sheet 工作簿（含重命名/移动识别）并行编排门面库
│   └── sheetsense-cli/     # `sheetsense` 命令行工具及 `--git` Git External Diff Driver
├── docs/
│   ├── usage.md            # CLI 参数全集、Git 集成与 Rust SDK 详细使用手册
│   └── sheetsense-spec.md  # 核心架构与四阶段算法技术规格书
└── tests/
    └── golden/             # Golden 基准测试数据集
```

---

## 安装与构建

环境要求：**Rust 1.89+**（纯 Rust 编译，无需安装任何 C/C++ 库或外部二进制依赖）。

```bash
# 直接从 crates.io 安装命令行工具 `sheetsense`
cargo install sheetsense-cli

# 或从源码克隆构建安装
git clone https://github.com/oslo254804746/sheetsense.git
cd sheetsense
cargo install --path crates/sheetsense-cli

# 查看版本与帮助
sheetsense --version
sheetsense --help
```

在已有 Rust 项目中作为 SDK 引入：

```toml
[dependencies]
sheetsense = "0.1"
```

> **WebAssembly（`wasm32-unknown-unknown`）接入**：
> - 若需在浏览器本地完整解析 `.xlsx` / `.xls` / `.xlsb` / `.ods` / `.csv` 并渲染 HTML / Markdown / JSON（同 [Playground](https://oslo254804746.github.io/sheetsense-demo/)），关闭默认的 `rayon` 多线程特性即可直接编译至 WASM：
>   ```toml
>   [dependencies]
>   sheetsense = { version = "0.1", default-features = false, features = ["serde"] }
>   ```
> - 若仅需零 IO 的四阶段内存矩阵对齐内核，也可单独引入 `sheetsense-core = "0.1"`。

---

## 快速上手（CLI）

### 1. 基础文件比对（CSV / TSV / Excel / ODS）

```bash
# 默认在终端输出中日韩对齐的彩色 ANSI 表格（`diff` 子命令可省略）
sheetsense diff old.csv new.csv
sheetsense old.xlsx new.xlsx

# 仅按需读取并比对多 Sheet Excel 工作簿中的单个工作表
sheetsense diff old.xlsx new.xlsx --sheet "道具配置表"

# 显式指定分隔符与严格字符编码校验
sheetsense diff old.csv new.csv -d ';' --encoding utf-8 --strict-encoding

# 导出带吸顶表头与行内字符级高亮的独立 HTML 报告
sheetsense diff old.xlsx new.xlsx -f html -o diff_report.html

# 输出适合贴入 GitHub PR / GitLab MR 评论的 Markdown 表格
sheetsense diff old.csv new.csv -f md

# 输出兼容 `daff patch` 回放的 Daff Highlighter CSV 或结构化 JSON AST
sheetsense diff old.csv new.csv -f csv -o diff_highlighter.csv
sheetsense diff old.csv new.csv -f json -o diff.json
```

### 2. 表头、主键、容差与移动策略控制

```bash
# 指定复合主键列（若列不存在或重复将立即报错退出码 2），并忽略时间戳与备注列
sheetsense diff old.csv new.csv -k id,region -I updated_at,remark

# Luban 等多行元数据导表（默认已开启 `--meta-prefix "##"` 自动冻结）
sheetsense diff items_old.csv items_new.csv --header-mode auto --meta-prefix "##"

# 显式指定第 0 行为列名行、冻结前 3 行为表头区
sheetsense diff items_old.csv items_new.csv --header-mode multi --key-row 0 --frozen-rows 3

# 忽略首尾空白、忽略大小写、设置数值比对容差 epsilon
sheetsense diff old.csv new.csv --ignore-whitespace --ignore-case --epsilon 1e-6

# 切换移动行展示策略：`follow-target`（默认跟随新位置）或 `split-delete-insert`（拆分为旧删+新插）
sheetsense diff old.csv new.csv --move-strategy split-delete-insert

# 展开全部未修改上下文行/列（不折叠为 `...`），并在有差异时返回退出码 1（适合 CI 门禁）
sheetsense diff old.csv new.csv --all-rows --all-cols --exit-code
```

### 3. 集成 Git External Diff Driver（`git diff` 直接看表格差异）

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
2. 配置 Git diff 驱动（支持前导 `-` 文件名、重命名及冲突未合并路径）：
   ```bash
   git config diff.sheetsense.command "sheetsense --git --"
   ```
   > 若希望配合 `git diff --ext-diff --exit-code` 使用 `--exit-code`，请同时设置 `git config diff.sheetsense.trustExitCode true`。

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

更多高级用法（自定义零拷贝 `TableView`、渲染参数定制、Highlighter 符号字典与完整 CLI 参数说明）请参阅 **[docs/usage.md](https://github.com/oslo254804746/sheetsense/blob/main/docs/usage.md)**。

---

## 开发与测试

```bash
# 运行全部单元测试、Doc-tests 与 Stage 1 ~ Stage 4 Golden 集成测试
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