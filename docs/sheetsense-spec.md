# SheetSense 技术架构与核心算法实现规格书（Phase 1 完整开发蓝图）

> [!IMPORTANT]
> **文档定位**：本规格书已完全自包含（Self-Contained）。在 `remote-projects` 会话中开发时，无需依赖本地 Haxe 环境或再去逆向原始 `.hx` 代码，直接按本规格书的数据结构、公式与边界约束实现即可避免所有“Haxe 误译为 Java”的历史陷阱。

---

## 一、 项目定位与范围边界

- **项目名称**：`SheetSense`（Workspace / 主包名：`sheetsense`，CLI 二进制名：`sheetsense`）
- **核心目标**：构建纯 Rust 编写的高性能智能表格（CSV / TSV / Excel）差异比对 SDK 与 CLI 工具，实现“行列增删改移仅影响关联单元，下移与重排不产生噪音污染”，同时提供丰富的人性化差异渲染与零外部依赖的内存级 SDK 调用。
- **首期范围（Phase 1）**：
  1. 多 Crate Workspace 架构（`core` / `io` / `render` / `sheetsense` / `cli`）。
  2. 双表智能对齐内核（自适应高基数列子集索引、重复列名回退对齐、多行冻结表头/游戏导表支持、最小块移动检测）。
  3. 并排双栏视图（Side-by-Side Grid）支持**跟随对齐（`FollowTarget`，默认）**与**物理行序拆分（`SplitDeleteInsert`，可选）**双策略。
  4. 多源 IO：CSV/TSV（自动分隔符探测 + UTF-8/BOM/GB18030 自动编码识别 + 锯齿行补齐）与 Excel 全格式（`.xlsx`, `.xlsm`, `.xls`, `.xlsb`, `.ods`）。
  5. 人性化渲染：Highlighter Table/CSV、HTML（独立页 + 嵌入片段 + 单元格内字符级高亮）、CJK 宽度精准对齐的 ANSI 终端彩色表格、Markdown 表格、JSON。
- **远期演进（Phase 2 Roadmap，首期仅预留数据结构字段，不实现逻辑）**：
  - `patch`：基于 Highlighter Diff 补丁表回放修改原表。
  - `merge`：基于共同祖先表 `parent` 的三路合并（3-Way Tabular Merge）与冲突标记（`!->`）及 Git Merge Driver。

---

## 二、 Workspace 目录与 Crate 职责划分

```text
sheetsense/
├── Cargo.toml                      # Workspace 根配置 (resolver = "2", edition = "2021" / "2024")
├── crates/
│   ├── sheetsense-core/            # 纯算法内核 (零 IO 依赖，可编译 wasm32-unknown-unknown)
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── table.rs            # TableView trait / DenseTable / InternedTable (字符串驻留加速)
│   │       ├── options.rs          # CompareOptions / HeaderMode / MoveDisplayStrategy
│   │       ├── index.rs            # 列子集哈希索引 Index & IndexPair (u64 预哈希 + 冲突频次统计)
│   │       ├── align.rs            # CompareTable 四阶段行列对齐与 Stationary-Barrier 归并排序
│   │       ├── mover.rs            # 最小块移动检测算法 (连续块贪心 + 大块数 LIS 兜底)
│   │       └── diff.rs             # StructuredDiff AST / SideBySideGrid / DiffSummary
│   ├── sheetsense-io/              # 文件与字节流解析层
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── encoding.rs         # BOM 与 UTF-8 / GB18030(GBK) 自动嗅探解码
│   │       ├── csv_io.rs           # CSV / TSV / SSV 读写、分隔符嗅探、锯齿行宽度归一化
│   │       └── excel_io.rs         # 基于 calamine 的多 Sheet 并发读取与单元格文本标准化
│   ├── sheetsense-render/          # 人性化可视化渲染层
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── highlighter.rs      # Daff 兼容 Highlighter 表格构建 (@:@ / ! / @@ / -> / ... 动态分隔符)
│   │       ├── html.rs             # HTML 独立页 / 片段 / CSS / 单元格内字符级 Inline Diff / 空白符可视化
│   │       ├── ansi.rs             # 终端彩色对齐输出 (基于 unicode-width 修复中文双宽对齐)
│   │       └── markdown.rs         # GitLab MR / PR 评论友好的 Markdown 差异表渲染
│   ├── sheetsense/                 # 顶层门面 SDK Crate (供业务方如 commit_platform 直接引入)
│   │   └── src/
│   │       ├── lib.rs              # 链式 Builder API: TableDiffer / WorkbookDiffer
│   │       └── workbook.rs         # 工作簿级多 Sheet 匹配、空表短路与并行 Diff 编排
│   └── sheetsense-cli/             # 命令行工具二进制 `sheetsense`
│       └── src/
│           └── main.rs             # CLI 参数解析与 Git Diff Driver (`--git`) 协议支持
└── tests/
    └── golden/                     # 黄金测试数据集 (空表、重复表头、导表、移动行、特殊分隔符等)
```

### 推荐基础依赖选型

| Crate | 用途 | 所在子包 |
| :--- | :--- | :--- |
| `ahash` 或 `rustc-hash` | 高速 `u64` 哈希计算（加速 31 轮列子集索引） | `sheetsense-core` |
| `serde` / `serde_json` | 结构化差异结果序列化（通过 `serde` feature 控制） | `sheetsense-core`, `sheetsense` |
| `thiserror` | 强类型错误定义（杜绝库内 `unwrap()` panic） | 各子包 |
| `csv` + `encoding_rs` | 标准 CSV 解析 + UTF-8/GB18030 零拷贝转码 | `sheetsense-io` |
| `calamine` | Excel 全格式内存解析（`.xlsx/.xlsm/.xls/.xlsb/.ods`） | `sheetsense-io` |
| `unicode-width` | 精确计算中日韩宽字符终端显示列宽 | `sheetsense-render` |
| `similar` | 修改单元格内部的字符/词级高亮（Inline Diff，可选） | `sheetsense-render` |
| `rayon`（可选 feature） | 多 Sheet 大型 Excel 工作簿并行比对 | `sheetsense` |
| `clap`（derive） | 现代命令行参数解析 | `sheetsense-cli` |

---

## 三、 核心数据结构定义（`sheetsense-core`）

### 1. 表格抽象与字符串驻留加速（`table.rs`）

为避免在多轮列子集索引中反复拼接字符串分配堆内存，内核对参与比对的左右双表做一次轻量级**词元驻留（Interning）**：

```rust
pub trait TableView {
    fn width(&self) -> usize;
    fn height(&self) -> usize;
    /// 越界时必须安全返回 None，绝不 panic
    fn cell(&self, col: usize, row: usize) -> Option<&str>;

    fn is_effectively_empty(&self) -> bool {
        if self.width() == 0 || self.height() == 0 {
            return true;
        }
        (0..self.height()).all(|r| {
            (0..self.width()).all(|c| self.cell(c, r).map_or(true, |s| s.trim().is_empty()))
        })
    }
}

/// 联合词元池化表：将 A、B 两表的归一化单元格映射为 u32 SymbolId（空值/null 固定映射为 SymbolId(0)）
pub struct InternedPair<'a> {
    // 归一化规则受 CompareOptions { ignore_whitespace, ignore_case } 控制
    // 后续 31 轮子集索引直接以 SmallVec<[SymbolId; 5]> 作为哈希键，零字符串分配！
}
```

### 2. 对齐单元与配置选项（`options.rs`）

```rust
/// 对齐单元：预留 parent 字段供 Phase 2 三路合并无缝扩展
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit {
    pub left: Option<usize>,   // 旧表 (A) 行/列索引
    pub right: Option<usize>,  // 新表 (B) 行/列索引
    pub parent: Option<usize>, // 祖先表 (P) 索引，Phase 1 恒为 None
}

/// 表头识别与多行冻结模式
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderMode {
    /// 自动在前 5 行内寻找最佳唯一列名匹配行；若首列连续以 "##" 开头（如 Luban 导表）则自动冻结连续元数据头
    Auto { meta_prefix: Option<String> },
    /// 单行表头（通常为第 0 行）
    SingleRow(usize),
    /// 多行表头（例如游戏配置表：key_row = 0 存字段名用于对齐列，frozen_rows = 3 冻结前 3 行按序原地比对）
    MultiRow { key_row: usize, frozen_rows: usize },
    /// 无表头纯数据矩阵
    None,
}

/// 并排双栏视图（Side-by-Side）下的行/列移动展示策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MoveDisplayStrategy {
    /// 默认推荐：跟随新表位置对齐（旧表第 100 行移至新表第 2 行时，拉取到第 2 行并排对比，仅标真实修改单元格）
    #[default]
    FollowTarget,
    /// 保持左右各自物理行号单调性（将移动行在并排视图中拆分为旧位置删除 + 新位置新增）
    SplitDeleteInsert,
}

#[derive(Debug, Clone)]
pub struct CompareOptions {
    pub header_mode: HeaderMode,
    pub primary_keys: Vec<String>,          // 显式指定主键列名（为空则启用自适应启发式）
    pub ignored_columns: Vec<String>,       // 忽略比对的列名
    pub ordered: bool,                      // 行序是否有意义（默认 true）
    pub move_strategy: MoveDisplayStrategy, // 并排视图移动策略
    pub context_rows: usize,                // Highlighter 折叠保留上下文行数（默认 1）
    pub context_cols: usize,                // Highlighter 折叠保留上下文列数（默认 1）
    pub show_unchanged_rows: bool,          // 是否展示全部未变更行
    pub show_unchanged_cols: bool,          // 是否展示全部未变更列
    pub ignore_whitespace: bool,            // 忽略首尾空白
    pub ignore_case: bool,                  // 忽略大小写
    pub ignore_epsilon: Option<f64>,        // 数值容差（如 Some(1e-6)）
}
```

---

## 四、 核心四阶段算法精确规范（含防错细节与创新优化）

```mermaid
flowchart TD
    S0["输入标准化与空表短路\n(杜绝 0 行 / 全空白格死循环)"] --> S1
    S1["阶段 1: 表头探测与两级列对齐\n1. 唯一列名精确锚定\n2. 锚点区间内重复列名/空表头局部位置回退对齐"] --> S2
    S2["阶段 2: 数据区行对齐 (主键或启发式)\n选 Top-5 高基数公共列 -> 遍历 2^k-1 子集\n仅当 spot_a == 1 && spot_b == 1 且冲突率 < 0.1 时锁定"] --> S3
    S3["阶段 3: 4 趟正反向邻域传播\n沿已锚定行的上下相邻位置顺势连接重复行与空行"] --> S4
    S4["阶段 4: Mover 移动检测 + Stationary-Barrier 归并排序\n避免移动行跨越删除行时把删除行提前拖走"] --> Out["输出 StructuredDiff / SideBySideGrid / Renderers"]
```

### 阶段 0：空表与退化边界短路
- 若 `a.is_effectively_empty() && b.is_effectively_empty()`：直接返回无差异空结果。
- 若仅 `a` 实质为空：返回全量新增（所有行、列记为 inserted）。
- 若仅 `b` 实质为空：返回全量删除（所有行、列记为 deleted）。
- **绝不**在原表上执行类似原版 `SimpleTable.trimBlank` 的无下界裁剪循环；若需裁剪末尾纯空行/列，使用 `while height > 0 && is_row_blank(height - 1) { height -= 1; }` 严格受 `usize > 0` 保护。

### 阶段 1：表头探测与增强型列对齐（`align_columns`）
1. **表头行定位**：
   - 若为 `HeaderMode::Auto`，在 `ra in 0..min(5, ha)` 与 `rb in 0..min(5, hb)` 中扫描：
     - 构建 `Map<&str, ColOccurrence>`，明确区分**三态**：`Absent`（不存在）、`Unique(col_idx)`（表内唯一）、`Duplicate(Vec<col_idx>)`（表内出现 $\ge 2$ 次，含多个空表头 `""`）。
     - 统计双方均为 `Unique` 且同名的列数 `ct`，选 `ct` 最大的一对 `(ra_best, rb_best)`。
     - 若配置了 `meta_prefix = Some("##")`（默认开启），检查从 `ra_best` 起向下连续多少行第 0 列以 `"##"` 开头，将其一并纳入 `frozen_header_rows`（冻结表头区）。
2. **第一级：唯一列名精确锚定**：
   - 所有在 A、B 中均为 `Unique` 且名字非空相等的列，直接锁定配对 `link_col(ca, cb)`。
3. **第二级：锚点间隙内的重复列/未命名列回退对齐（超越原版 Daff）**：
   - 原版 Daff 会把所有 `Duplicate` 列全部丢弃或标为删增。
   - 在 `SheetSense` 中，按已锁定的锚定列将列空间切分为若干间隙区间 `(prev_anchor_a..next_anchor_a, prev_anchor_b..next_anchor_b)`：
     - 在同一间隙内，若有同名重复列（如两个 `"备注"` 或两个 `""`），按相对出现顺序一对一配对！
     - 若间隙内只剩不同名的未配对列，仅当列数据重合度高于阈值（例如非空单元格相等比例 $> 0.5$，视为**列重命名** `col_rename`）时配对，否则分别记为删除列 `(Some(ca), None)` 与新增列 `(None, Some(cb))`。

### 阶段 2：多子集高基数唯一键索引（`align_rows_by_subsets`）
设冻结表头高度分别为 `ha_hdr` 与 `hb_hdr`（表头行内部按序对齐，不混入数据区索引）。对数据区 `ha_hdr..ha` 与 `hb_hdr..hb`：
1. 若 `primary_keys` 非空：直接取对应公共列构建单个 `IndexPair`，凡 `spot_a == 1 && spot_b == 1` 且键非全空者直接配对。
2. 若未指定主键（自适应启发式）：
   - 取所有未忽略的已配对公共列 `common_cols`。
   - 计算每列在 A、B 数据区的唯一词元数之和 `cardinality`，按 `(cardinality 降序, 列序号升序)` 排序，取前 `N = min(5, common_cols.len())` 列。
   - 设 `top = 1usize << cols.len()`，按 `mask` 从 `1` 遍历到 `top - 1`（若待匹配行数 `pending_a == 0` 提前终止）：
     - 提取 `mask` 二进制位为 `1` 的列组合，为 A、B 数据行构建哈希表 `Map<SmallVec<[SymbolId; 5]>, RowLocations>`，同时记录最大单键冲突频次 `top_freq = max(top_freq_a, top_freq_b)`。
     - **浮点除法质量门控（注意必须用 `f64`！）**：
       $$\text{ratio} = \frac{\text{top\_freq as f64}}{(\max(H_a, H_b, 1) + 20) \text{ as f64}}$$
       若 `ratio >= 0.1` 且 `(accepted_index_count > 0 || mask < top - 1)`，说明该列组合区分度太差，跳过本轮。
     - 遍历当前仍处于 `pending_a` 的行 `ra`（按行号升序遍历以保证确定性，**不要依赖随机 HashMap 迭代顺序**！）：
       - 若该行组合键非全空，且在 A 中出现次数 `spot_a == 1`、在 B 中出现次数 `spot_b == 1`，且目标行 `rb` 尚未配对，则锁定 `link_row(ra, rb)`！
     - 当 `mask == top - 1` 时，保留该最宽索引作为 `index_top` 供阶段 3 使用。

### 阶段 3：四趟正反向邻域传播（`propagate_neighbors`）
针对完全相同的重复数据行、无唯一键行或表内空分隔行，基于 `index_top`（全公共列签名）执行 4 趟线性扫描：
1. **A 正向扫描**（`ra` 从 `ha_hdr` 到 `ha - 1`）：维护期望游标 `expected_rb: Option<usize>`。若 `ra` 已配对到 `rb2`，更新 `expected_rb = rb2.checked_add(1)`；若 `ra` 未配对，检查 `expected_rb` 是否在 `hb_hdr..hb` 范围内、尚未被占用、且 `key_a(ra) == key_b(rb)`（此处允许全空键，使锚点后的空行也能顺势对齐），若是则锁定 `link_row(ra, rb)` 并令 `expected_rb += 1`。
2. **A 反向扫描**（`ra` 从 `ha - 1` 递减到 `ha_hdr`）：同上，步长改为 `-1`（使用 `checked_sub(1)` 防止 `usize` 下溢）。
3. **B 正向扫描** 与 **B 反向扫描**：对 B 侧剩余未配对行做对称扫描。
4. 最后将剩余未配对的 `ra` 标记为删除 `Unit { left: Some(ra), right: None, parent: None }`，剩余未配对的 `rb` 标记为新增 `Unit { left: None, right: Some(rb), parent: None }`。

### 阶段 4：最小块移动检测（`Mover`）与 Stationary-Barrier 统一排序（关键创新点！）

> [!TIP]
> **为什么“跟随对齐”不仅完全可行，而且比手写偏移简单得多？**
> 原版 `Alignment.toOrder3()` 直接把匹配行与新增行按 `right` 升序排列，天然就把移动行拉到了新表对应位置！原版唯一隐藏的瑕疵是：当旧表第 `100` 行上移到新表第 `2` 行，且旧表第 `50` 行被删除时，原版判断 `ur.left > ul.left`（`100 > 50`）会把被删的第 `50` 行错误地提前插到第 `2` 行前面。通过下面的 **Stationary-Barrier（不动主干屏障）归并法**，只需 10 行逻辑即可完美解决！

1. **先对匹配对运行 `Mover` 识别移动项**：
   - 提取所有双边匹配单元 `(l, r)`（按 `r` 升序排列）。
   - 将在旧表中也是连续相邻（`l_curr == l_prev + 1`）的序列合并为连续块 `Block { id, src_pos, dest_pos, len }`。
   - 若块数 $\le 512$，复用 Daff 经典贪心：按 `(len 降序, id 升序)` 依次弹出最长主干块，凡与当前主干块相对左右关系翻转（`(b.src_pos < ref.src_pos) != (b.dest_pos < ref.dest_pos)`）的短块标记为 `is_moved = true` 并移除；若块数 $> 512$（极端万行随机打乱表），直接对 `l` 序列求 $O(K \log K)$ **最长递增子序列（LIS）**，不在 LIS 中的单元标为 `is_moved = true`。
   - **数学性质保证**：所有未被标为移动的 **不动主干单元（Stationary Units）**，在按 `right` 升序排列的同时，其 `left` 也**严格单调递增**！
2. **Stationary-Barrier 双指针归并生成 `unified_units: Vec<Unit>`**：
   - `remotes`：所有 `right.is_some()` 的单元，按 `right` 升序排列。
   - `locals`：所有纯删除单元 `(Some(l), None)`，按 `left` 升序排列。
   - 双指针遍历 `remotes[at_r]` 与 `locals[at_l]`：
     - **仅当 `remotes[at_r]` 是不动主干单元（`!is_moved`）且 `ur.left > ul.left` 时**，输出删除单元 `locals[at_l]`，`at_l += 1`；
     - 否则输出 `remotes[at_r]`，`at_r += 1`。
     - 循环结束后追加剩余 `locals[at_l..]`。
3. **双策略生成 `SideBySideGrid`（单次遍历 $O(H \cdot W)$，零 `Vec::insert`）**：
   - **`MoveDisplayStrategy::FollowTarget`（默认跟随对齐）**：
     直接使用上述 `unified_rows` 与 `unified_cols`！对每个 `(u_row, row_unit)` 和 `(u_col, col_unit)`：
     - `left_grid[u_row][u_col]` 取 `(row_unit.left, col_unit.left)` 对应旧表值（无则空串 `""`）；
     - `right_grid[u_row][u_col]` 取 `(row_unit.right, col_unit.right)` 对应新表值（无则空串 `""`）；
     - 单元格操作类型按严格优先级合并：**`Deleted ("d") > Added ("a") > Modified ("m")`**，并单独在 `moved_rows / moved_cols` 元数据中记录移动轨迹。
   - **`MoveDisplayStrategy::SplitDeleteInsert`（物理行序兜底）**：
     在执行步骤 2 归并前，将 `is_moved == true` 的单元拆解为一个纯删除 `(Some(l), None)` 和一个纯新增 `(None, Some(r))`，即可保证左右双栏物理行号同时严格单调。

---

## 五、 人性化渲染层与多源 IO 关键细节

### 1. Highlighter 格式与动态分隔符防冲突（`highlighter.rs`）
- 复刻 Daff 经典的标记体系：左上角索引头 `@:@`、列变更行 `!`（`+++` 新增列、`---` 删除列、`(旧列名)` 重命名列、`:` 移动列）、表头行 `@@`、上下文折叠省略行/列 `...`。
- **动态分隔符计算**：扫描全表单元格，若存在字符串包含 `"->"`，则自动循环前缀 `"-"` 升级为 `"-->"`、`"--->"` 直至全表无子串冲突；且 SDK 内部 `StructuredDiff` 直接从内存 `Alignment` 构建，**彻底抛弃“先转文本再用 `split("->")` 解析”的脆弱做法**。

### 2. 终端彩色渲染与中文对齐修复（`ansi.rs`）
- 采用 $\mu + 2\sigma$（均值 + 2 倍标准差，向上取整并与表头宽度取 `max`）智能计算每列推荐宽度，防止个别超长单元格撑爆整张终端表；总宽超阈值时自动切换紧凑流式模式。
- **CJK 宽度修正**：计算填充空格数时，严禁使用 `.len()`（字节数）或 `.chars().count()`（字符数），统一使用 `unicode_width::UnicodeWidthStr::width()`，确保中英文混排表格在终端中边框与逗号丝滑垂直对齐。

### 3. HTML 渲染器（`html.rs`）
- 支持输出独立完整页面（内置美观样式表、表头 `position: sticky` 吸顶）或纯 `<table>` HTML 片段。
- 支持修改单元格内细粒度差异展示：纯空白差异自动替换为可见符号 `␣`（U+2423），长文本修改可选开启基于 `similar` 的行内 `<del>` / `<ins>` 高亮。

### 4. CSV / Excel IO 健壮性（`sheetsense-io`）
- **编码自动识别**：按顺序检测 `UTF-8 BOM` -> `UTF-16 LE/BE BOM` -> 严格 `UTF-8` 校验 -> 回退 `GB18030`（超集兼容 `GBK` / `GB2312`），解决国内 Windows Excel 导出的 CSV 乱码顽疾。
- **锯齿行（Jagged Rows）保留**：CSV 每行字段数不一致时，取全表**最大行宽**作为 `width`，短行自动视为空格，修复原版 `Csv.hx` 以第 0 行锁死宽度导致后续扩展列丢失的缺陷。
- **Excel 单元格规范化**：`String` 统一 `\r\n` / `\r` 为 `\n` 并按选项 trim；区分空单元格与数值 `0`；妥善格式化日期时间与布尔值。

---

## 六、 高层 SDK 接口与 `commit_platform` 无缝替换契约

### 1. 通用 SDK 调用示例（`sheetsense`）

```rust
use sheetsense::{CompareOptions, HeaderMode, MoveDisplayStrategy, SheetSense};

// 1. 一行代码比对 CSV 并输出多种人性化视图
let report = SheetSense::builder()
    .header_mode(HeaderMode::Auto { meta_prefix: Some("##".into()) })
    .move_strategy(MoveDisplayStrategy::FollowTarget)
    .ignore_whitespace(true)
    .diff_csv_bytes(&old_csv, &new_csv)?;

println!("{}", report.render_ansi());          // 终端彩色 CJK 对齐视图
let html = report.render_html_fragment();      // Web 前端可直接渲染的 HTML
let md = report.render_markdown();             // MR 评论 / AI Review 摘要

// 2. Excel 多工作簿比对与并排双栏网格提取（零子进程、零临时文件）
let wb_report = SheetSense::builder()
    .diff_excel_bytes(old_xlsx.as_deref(), new_xlsx.as_deref())?;

for sheet in wb_report.sheets() {
    let grid = sheet.side_by_side();
    // grid.left_sparse() / grid.right_sparse() -> HashMap<(u32, u32), String>
    // grid.diff_cells()                        -> &[(usize, usize, DiffOp)] (已按 d > a > m 合并排序)
    // grid.inserted_rows / grid.inserted_cols / grid.deleted_rows / grid.deleted_cols
    // grid.moved_rows / grid.moved_cols
}
```

### 2. 后续替换 `commit_platform_agent` 的收益清单
当 `SheetSense` 开发完成后，回到 `commit_platform` 只需极小改动即可完成毕业级重构：
- 直接删除 [daff_parser.rs](file:///d:/private/RustRoverProjects/commit_platform/commit_platform_agent/src/util/daff_parser.rs)（483 行）与 [excel_utils_v2.rs](file:///d:/private/RustRoverProjects/commit_platform/commit_platform_agent/src/util/excel_utils_v2.rs)（1405 行）中的 `DAFF_PATH`、`NamedTempFile`、`Command` 进程派生、表头去重替换与 `ExcelEditor` 手工偏移计算，浓缩为百余行纯内存 DTO 转换代码。
- [agent.Dockerfile](file:///d:/private/RustRoverProjects/commit_platform/commit_platform_agent/docker-files/agent.Dockerfile) 与 [self-hosted.Dockerfile](file:///d:/private/RustRoverProjects/commit_platform/commit_platform_agent/docker-files/self-hosted.Dockerfile) 彻底解绑 `rust-aliyun-coopy` 定制基础镜像，回归标准轻量 Debian/Distroless 镜像。
- 可顺手在 Git/SVN diff 链路中将 `.csv` / `.tsv` 接入 `SheetSense`，让仓库内的 CSV 配置表也拥有与 Excel 同等的智能结构化比对体验。

---

## 七、 分阶段开发计划与黄金验收测试矩阵

建议在 `remote-projects` 中按以下 **4 个递进 Stage** 推进，每完成一步即运行 `cargo test --workspace` 闭环：

| 阶段 | 交付目标 | 必测黄金用例（Golden Test Cases） |
| :--- | :--- | :--- |
| **Stage 1: `sheetsense-core`** | 完成 `TableView`、词元驻留、4 阶段对齐、`Mover`、`Stationary-Barrier` 归并、`StructuredDiff` 与 `SideBySideGrid` | 1. 全空表 / `1x1` 空串表 / 单侧空表不死循环不 panic<br>2. 中间增删多行后，下方万行数据 0 误报<br>3. 第 0 列 ID 被修改时，依靠其余列子集仍能精准识别同行修改<br>4. 重复表头列（`tag, tag`）与多个空表头列（`"", ""`）正确配对<br>5. `##var / ##type / ##desc` 多行导表表头冻结不乱序<br>6. 第 100 行上移至第 2 行同时删除第 50 行，`FollowTarget` 与 `SplitDeleteInsert` 双模式坐标均精确无误 |
| **Stage 2: `sheetsense-io`** | 完成 UTF-8/GB18030 编码嗅探、CSV/TSV 锯齿行解析与 `calamine` Excel 多格式加载 | 1. GBK 编码中文 CSV 自动无损解析<br>2. 首行 2 列、数据行 5 列的锯齿 CSV 不丢列<br>3. 损坏的 `.xlsx/.xls` 字节流优雅返回 `Err` 不 panic |
| **Stage 3: `sheetsense-render`** | 完成 Highlighter、HTML、CJK ANSI 终端、Markdown、JSON 渲染器 | 1. 单元格含 `"Lv1->Lv2"` 及 `"..."` 时动态升级 `"-->"` 且不误伤未改单元格<br>2. 中英混排表格 ANSI 输出列宽垂直对齐校验<br>3. HTML 转义防 XSS 注入校验与字符级高亮校验 |
| **Stage 4: `sheetsense` & `cli`** | 完成顶层 Builder SDK、工作簿并行调度、CLI 二进制与性能基准测试 | 1. 20,000 行 × 80 列大表内存比对耗时基准测试（目标 `< 50ms`）<br>2. CLI 支持 `sheetsense diff a.csv b.csv`、`--output-format html/md/json/csv`、`--git` 模式端到端测试 |

---

## 八、 可直接复制给 `remote-projects` 会话的启动 Prompt

当您切换到 `remote-projects` 创建新项目开发时，可以直接把本规格书文件放进仓库（如 `docs/sheetsense-spec.md`），然后发送以下指令即可直接高质量开工：

```markdown
请先完整阅读 `docs/sheetsense-spec.md` 技术规格书。
我们要从零初始化并开发纯 Rust 智能表格（CSV/Excel）差异比对工具 `SheetSense`（多 Crate Cargo Workspace：`sheetsense-core`、`sheetsense-io`、`sheetsense-render`、`sheetsense`、`sheetsense-cli`）。

严格遵守规格书中的设计约束：
1. 严禁机械套用 Java/Haxe 直译习惯：所有比率阈值使用 `f64` 浮点计算，所有表格访问越界安全返回 `Option`，无外部二进制依赖，库代码中禁止对输入数据使用 `unwrap()`。
2. 完整实现四阶段对齐算法（含锚点间隙内重复列名回退对齐、`##` 多行冻结表头支持、`Mover` 移动检测以及修复移动行跨越删除行问题的 Stationary-Barrier 归并排序），并在 `SideBySideGrid` 中同时支持 `FollowTarget`（默认）与 `SplitDeleteInsert` 两种移动展示策略。
3. IO 层支持 CSV/TSV（含 UTF-8/BOM/GB18030 自动编码探测与锯齿行补齐）和基于 `calamine` 的全格式 Excel 解析；渲染层支持 Daff Highlighter（含动态分隔符防冲突）、HTML、基于 `unicode-width` 修复中文对齐的 ANSI 终端渲染及 Markdown。
4. 请按规格书第七节的 Stage 1 -> Stage 4 顺序分阶段推进，每个阶段补齐对应的 Golden 单元测试并确保 `cargo test --workspace` 与 `cargo clippy --workspace` 全部通过。
```
