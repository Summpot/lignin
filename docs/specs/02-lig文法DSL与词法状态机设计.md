# 02 - .lig 文法 DSL 与词法状态机设计（End-State Spec）

**定位**：`.lig` 是 Lignin 的静态声明式文法、无状态词法与强类型 AST Schema 定义语言，采用**纯 S 表达式（Pure S-Expression）风格**，与查询/重写语言 LigninQL（`.ligq`）共享同一套极简 Reader 词法，同时保持文法定义与查询逻辑的职责分离。

---

## 1. 核心设计原则与不变量

1. **文法即强类型 AST Schema**：规则声明直接决定生成的 Rust 结构体（`struct`）、枚举（`enum`）与强类型字段访问器，不依赖运行时节点字符串匹配。
2. **无状态词法与解析器驱动上下文**：Stage 1 词法器保持完全无状态，所有跨语法嵌套（字符串插值、JSX、正则/除号歧义、泛型尖括号）由解析器按调用栈显式切换 `LexMode`；缩进块与自动分号插入分别由解析器作用域布局原语（`@layout-block`）与两类声明式 ASI 机制承载，无需手写外部 `scanner.c`，也不存在游离于语法栈之外的可变词法过滤器。
3. **源码字节无损不变量（Lossless Invariant）**：Stage 1 扫描的每一个原始字节均归属真实 Token 或 Trivia，绝不丢弃任何字符；语法推导出的缩进开闭与隐式终结符以**零宽度虚拟 Token**锚定注入，保证 Red-Green 树拼接还原与源码字节级完全一致。
4. **显式消歧**：默认强制静态 LL(1) 校验，避免 PEG 隐式顺序覆盖与无界回溯；非 LL(1) 冲突通过显式 `(guard (peek ...) ...)`、静态上下文标志 `:ctx`、线性 Cover Grammar 或局部 `(try ...)` 消歧。
5. **最小化解析边界状态快照**：由于词法器无隐藏栈，任意 `@boundary` 入口/出口状态收敛为平坦的 `ParseBoundaryState`（`lex_mode`、`ctx_mask`、`prev_kind` 及仅缩进语言使用的 `layout_stack`），天然与 `peek(k)` 前瞻、`(try ...)` 零成本回滚及 Tier 1/2 块级增量切分与状态恢复对齐。
6. **表面语法同构（Homoiconic S-Expr）**：所有顶层表单、文法组合子、关键字参数（`:key val`）与注解均采用统一纯 S 表达式书写，使 Stage 0 引导前端与正式编译器得以经 `SExprView` 共享同一套完整表单解码器（详见 07 §3），彻底消除冻结 Stage-0 语法子集限制，同时完整保留 Stage 0 → Stage 1 → Stage 2 自举闭环与 `.lig` 无损格式化能力。

### 1.1 表面词法契约（Reader Lexicon）与命名约定

1. **极简 Reader 词法**：`.lig` 源码仅由以下 6 类词法单元构成，不使用 `[...]`、`{...}`、`->`、`::` 或中缀运算符（与 05 LigninQL 一致）：
   * **列表**：圆括号 `(...)`；
   * **符号（Symbol）**：表单头、标识符与规则名；
   * **关键字（Keyword）**：以冒号引导的命名参数键（如 `:mode`、`:assoc`、`:no-struct-lit`）；
   * **字面量**：双引号字符串 `"..."`、正则字面量 `#rx"..."` 及**计数定界原始正则 `#rx#*"..."#*`**（如 `#rx#"..."#`、`#rx##"..."##`，由 `delimited` 词法原语支撑，免除引号/反斜杠二次转义与 `/` 词法歧义）、十进制整数、`true` / `false`；
   * **路径符号**：模块路径使用 `/` 分隔（如 `std/traits`、`std/layout`）；
   * **注释**：分号 `;` / `;;` 至行尾。
2. **命名风格与 Rust 映射**：
   * 表单头、字段名、上下文标志、关键字参数与注解统一采用 **kebab-case**（如 `allow-nl`、`no-struct-lit`、`@validate-lhs`、`@contributes-interface`、`@layout-block`）；
   * 语法规则、节点与类型名采用 **PascalCase**（如 `FuncDef`、`Expr`、`LayoutFrame`）；
   * Token 类别与常量采用 **UPPER_SNAKE_CASE**（如 `IDENT`、`NEWLINE`、`INDENT`、`DEDENT`、`SEMI`）；
   * 代码生成期自动将 kebab-case 映射为 Rust `snake_case`（`-` → `_`）；全套架构文档正文中提及 `@boundary(erased)`、`@contributes_interface` 等记法时均视为对应 S 表达式注解的概念简称。
3. **两阶段条件表单严格隔离与一等上下文终结符（零符号重载）**：
   * **编译期模板条件展开**：`(when-ct <flag-expr> <item...>)`；
   * **解析期前瞻/上下文/布局分支守卫**：`(guard <pred> <branch>)`；
   * **一等上下文终结符 `(tok KIND "text")`**：同时用于 `peek` 非消费前瞻与 `node` 序列消费项，原生覆盖软关键字与上下文保留字，避免与带 `:ctx` 参数的规则调用 `(Expr :no-struct-lit false)` 发生头部歧义。

---

## 2. 两阶段无状态词法与解析器驱动上下文管线

源码字节流进入解析器前不再经过独立可变状态的 Stage 3 过滤器，而是由**纯函数按需扫描器**与**解析器调用栈**协同驱动：

```text
Source Bytes + (byte_pos, active LexModeId)
   │
   ▼  [Stage 1: Stateless On-Demand Raw Lexer (ASCII DFA + SIMD Scan + UCD-Trie + Delimited + Template META_VAR)]
   │  [Stage 2: Pure Local Trivia Skipping & LayoutFacts Extraction]
ScannedToken (TokenKind + Span + Trivia Span + LayoutFacts)
   │
   ▼  [4-Slot Pure Scan Cache keyed by (byte_pos, lex_mode, prev_kind)]
Recursive Descent + Pratt Parser
   ├── (with-lex-mode ...)       ──► 切换当前调用作用域的 LexModeId
   ├── (:ctx ...)                ──► 控制隐式续行 (allow-nl) 与语法上下文禁令
   ├── (@layout-block ...)       ──► 维护作用域绑定 layout_stack 并双锚点发射虚拟 Token
   └── (asi ...) / (virtual ...) ──► 词法触发型（Go）与语法驱动型（JS/TS/Python）虚拟终结符
   │
   ▼  FlatEvent Stream (16 B/event)
TreeSink (Safe Rust) ──► Red-Green Tree (Lossless CST)
```

### 2.1 Stage 1：无状态按需 Raw Lexer（多 Mode DFA + 动态定界符 + 虚拟 Token 显式声明 + 模板元变量）

* **确定性 DFA 与 Unicode 等价类两段式代码生成**：每个 `mode` 编译为独立的确定性有限状态机，单字符吞吐无正则回溯：
  * **ASCII 快速路径（`0x00..=0x7F`）**：编译为紧凑字节跳转表并结合 03 §5.2 的 7 条 SIMD 自环批量扫描原语，保证核心词法吞吐。
  * **非 ASCII Unicode 压缩等价类表（Byte-Class / UCD-Trie）**：面向 Python 3（PEP 3131）与 Go 等支持完整 Unicode 标识符（`XID_Start` / `XID_Continue`）的语言，将非 ASCII UTF-8 字符映射至编译期压缩等价类表后再查 DFA 转移，避免生成庞大的裸字节 DFA 代码。
* **严格无状态与 Mode 继承**：`scan_next(src, byte_pos, mode)` 为无副作用纯函数，**禁止**在词法规则中声明 `:push` / `:pop` / `:switch` 隐式状态栈动作；跨规则嵌套的词法模式切换一律由解析器规则经 `(with-lex-mode <mode> ...)` 驱动。支持 `(mode child :extends parent ...)` 复用并局部覆写父模式规则。
* **单 Token 自闭合动态定界符（`delimited`）**：原生支持开定界符后立即进入字面量正文的成对计数、标签或嵌套定界（如 `.lig` 自身的 `#rx#"..."#` 原始正则、Rust 原始字符串 `r###"..."###`、Lua 长字符串 `[==[...]==]`、Markdown 围栏代码块与嵌套块注释 `/* /* */ */`），在单次 `scan_next` 调用内部完成匹配：

```lisp
(lexer
  (mode default
    ;; 使用 .lig 自身计数定界原始正则 #rx#"..."# 免除引号二次转义
    ;; 捕获 # 数量并要求结束定界符精确匹配相同数量
    (token RAW_STR   (delimited :open #rx#"r(#*)""#   :close #rx#""$1"#))
    (token RAW_REGEX (delimited :open #rx#"#rx(#*)""# :close #rx#""$1"#))))
```

**边界限定**：`delimited` 专指开定界符后立即进入字面量正文的语法；Ruby/Shell 等同行延迟消费的多行队列式 Heredoc（如 `foo(<<~A, <<~B)\n...\nA\n...\nB`）交由显式延迟队列词法模式或 Tier B 扩展处理。

* **一等虚拟 Token 声明（`virtual-token`）**：零宽虚拟语法标记必须在 `(lexer ...)` 顶层以 `(virtual-token INDENT DEDENT NEWLINE SEMI ...)` 显式声明，由编译器分配独立 `SyntaxKind` 且不进入任何 Stage 1 DFA 转移表，**严禁**使用 `#rx"\x01"` 等不可打印字符占位 Hack，避免污染真实源码扫描。
* **模板预解析模式（`TemplateMode` 元变量词法注入）**：所有由 `.lig` 生成的 Raw Lexer 内置可选模板模式。05 号重写引擎预解析原生代码片段模板（如 `(go-expr "$?client.Execute($?opts, $?sql)")`）时，Stage 1 在词法期直接识别无碰撞元变量前缀（默认 `$?ident`，可配置自定义 Sigil）并发射 `META_VAR` Token，交由解析器按槽位接纳。

### 2.2 Stage 2：无状态局部 Trivia 分类与 `LayoutFacts` 信号

`(trivia ...)` 声明的 Token（空格、注释、显式反斜杠续行符以及带 `:newline true` 标记的物理换行）对语法规则透明，由 `TreeSink` 按 Leading / Trailing Trivia 归属无损保留。每次 `scan_next` 跳过当前字节位置前的连续 Trivia 切片时，纯局部计算并随 `ScannedToken` 返回只读 `LayoutFacts`：

* **`:newline` 属性**：在 `(trivia NEWLINE #rx"\r?\n" :newline true)` 或 `(trivia BLOCK_COMMENT ... :newline-if-contains "\n")` 上显式声明；显式反斜杠续行符 `(trivia CONT #rx"\\\r?\n")` 不标注 `:newline`，自然屏蔽换行信号。
* **`has-preceding-newline`**（Rust 侧 `has_preceding_newline: bool`）：前导 Trivia 切片中是否包含至少一个触发换行属性的 Trivia（涵盖含至少一个换行的多行块注释 `/* \n */`，用于 Go/JS/Python 换行判定）。空行与纯注释行自动归并进同一段前导 Trivia，无需额外降级规则。
* **`line-indent-range`**（Rust 侧 `line_indent_range: TextRange`）：若 `has_preceding_newline` 为 `true`（或处于文件/切片行首），记录当前非 Trivia Token 所在物理行行首连续水平空白 `[ \t]*` 的原始字节区间；否则为空区间。
* **`is-joint-with-prev`**（Rust 侧 `is_joint_with_prev: bool`）：当前 Token 与前一已消费真实 Token 之间是否存在零字节 Trivia（即物理紧邻），供 `guard` 组合多字符上下文运算符（如 C++/Rust/Java 泛型嵌套闭合拆分 `>>`）。

### 2.3 解析器驱动上下文词法、作用域布局与两类 ASI

#### A. 解析器驱动词法切换：`(with-lex-mode <mode> <body...>)`

在任意 `node`、`choice` 或 `pratt` 分支中显式限定子表达式的词法模式；退出作用域时自动恢复外层 `LexModeId`，使嵌套深度与解析器调用栈 1:1 绑定：

```lisp
;; 示例 1：Python 嵌套 f-string（零词法 mode_stack，错误恢复自动退栈）
(node FString
  "f\"" (* (alt (with-lex-mode fstring-double FStringText) FStringInterp)) "\"")

(node FStringInterp
  "{" (with-lex-mode default (Expr :allow-nl true)) "}")

;; 示例 2：JS/TS 正则字面量 vs 除号歧义（atom 位置自动重扫为 regex-allowed）
(pratt Expr
  (atom
    (with-lex-mode regex-allowed RegexLit)
    IdentExpr
    ParenExpr)
  (prec
    (infix 50 :assoc left DivOp "/")))
```

#### B. 隐式续行与换行控制：复用静态 `:ctx`

对换行敏感语言（Python），在表达式与语句规则上声明 `(:ctx (allow-nl bool false))`：

* `allow-nl == false` 时，中缀/后缀循环与行内序列遇到 `(has-preceding-newline)` 停止推进；
* 进入 `ParenExpr`、`ListExpr`、`DictExpr`、`ArgList` 时按 `§4.4` 作用域重置契约切为 `(:ctx (allow-nl true))`；
* 当用户代码存在未闭合 `(` 并触发外层 `RecoverySet` 错误恢复时，规则返回即自动恢复 `allow-nl == false`，彻底消除全局 `paren-depth` 卡死导致的全文件状态毒化。

#### C. 作用域绑定缩进布局：`(@layout-block ...)`

`ParserState` 原生持有与调用栈严格配对的 `layout_stack`（元素为 8 字节 `LayoutFrame { col_primary: u32, col_secondary: u32 }`），通过节点体首元数据子句声明：

```lisp
;; Python 缩进块（CPython 双列宽 + 错位退缩进栈顶原地收敛）
(node BlockSuite
  (@layout-block :metric      cpython-dual-tab8
                 :rule        strict-greater
                 :open        INDENT
                 :close       DEDENT
                 :on-misalign converge-top)
  (field stmts (+ Stmt)))

;; Haskell 布局块（首 Token 对齐 + 显式关键字提前闭合）
(node LetBindings
  (@layout-block :metric   col-1
                 :rule     align-first-token
                 :close-on (KW_IN)
                 :open     V_LBRACE
                 :close    V_RBRACE)
  (field decls (+ LocalDecl)))
```

* **度量策略（`:metric`）**：内置 `cpython-dual-tab8`（按 CPython 双列宽算法计算 `tabstop=8` 与 `tabstop=1` 并检出 `TabError`）、`col-1`（逐字符列宽）与 `byte-col`（字节偏移列宽）。
* **对齐规则（`:rule`）**：支持 `strict-greater`（子块列宽严格大于父块，如 Python/YAML）与 `align-first-token`（以块首 Token 所在列为基准，支持单行/多行对齐，如 Haskell/Scala 3）。
* **双锚点虚拟事件发射**：
  * **进入块（`LayoutEnter`）**：检查当前 Token 的布局列是否满足 `:rule`。满足则压入新 `LayoutFrame` 并发射锚定于**当前真实 Token 起始字节偏移处**的 `VirtualAtToken(open)`（行首空白与块首 Trivia 归属缩进块内部首条语句，与 `lex_range.start()` 对齐）；不满足则发射 `MissingRequired(open)` 与诊断，不压栈并安全退出。
  * **循环推进（`LayoutCheck`）**：每轮迭代前校验下一 Token 缩进列、`:close-on` 关键字或切片/文件末尾；若命中退缩进（或 `:close-on` / 切片尾）则终止块内循环；若命中错位退缩进（介于次栈顶与栈顶之间）且 `:on-misalign converge-top`，记录诊断并将当前栈顶原地收敛至新列宽（维持 `layout_stack` 严格递增、`INDENT`/`DEDENT` 全局配对守恒，且同错位列后续兄弟行零虚假 `INDENT`）。
  * **退出块（`LayoutExit`）**：无论正常结束或错误恢复跳出，必弹出本帧并发射锚定于**前一有效非 Trivia Token 行尾**的 `VirtualBeforeTrivia(close, threshold = popped.col_primary)`，供 `TreeSink` 按 `03 §1.3` 严格递减阈值序列分层切分多级块尾注释行。

#### D. 两类自动分号插入 / 隐式语句终结

Lignin 明确区分两种本质不同的隐式终结语义：

1. **语法驱动型（JS / TS ASI、Python 逻辑行终结）**：零额外词法状态，直接在规则中通过 `(virtual KIND :anchor before-trivia :when <pred>)` 声明，守卫谓词可组合 `(has-preceding-newline)`、`(at-eof)`、`(at-layout-close)`、`(peek ...)` 与 `:ctx` 标志：
   ```lisp
   ;; Python 语句逻辑换行终结（显式 `;` 或零宽虚拟 NEWLINE）
   (template py-stmt-end ()
     (alt ";" (virtual NEWLINE :anchor before-trivia
                       :when (or (has-preceding-newline) (at-eof) (at-layout-close)))))

   ;; JS/TS 语法驱动 ASI + [no LineTerminator here] 守卫
   (template js-semi ()
     (alt ";" (virtual SEMI :anchor before-trivia
                       :when (or (has-preceding-newline) (at-eof) (peek "}")))))

   (node ReturnStmt
     "return" (? (guard (not (has-preceding-newline)) (field arg Expr))) (js-semi))
   ```
2. **词法触发型（Go ASI）**：Go 在任意上下文（含括号内）只要前一已消费真实 Token 属于触发集且后接物理换行、跨行块注释或 EOF 即插入分号。在 `(grammar ...)` 顶层声明：
   ```lisp
   (grammar go
     (asi :mode lexical
          :token SEMI
          :triggers (IDENT INT FLOAT IMAG RUNE STRING
                     KW_BREAK KW_CONTINUE KW_FALLTHROUGH KW_RETURN
                     INC DEC RPAREN RBRACK RBRACE)))
   ```
   仅启用此声明的语言在 `LirRuntimeCtx` 中激活 2 字节标量 `prev_kind`；当 `prev_kind` 命中 `:triggers` 且当前 Token 满足 `has_preceding_newline || at_eof` 时，解析器视界自动呈现零宽虚拟 `SEMI`（锚定 `before-trivia`，`threshold = u32::MAX`），消费后将 `prev_kind` 置为 `SEMI` 且不推进 `src_pos`。`prev_kind` 作为 2 字节纯标量纳入 4 槽扫描缓存键，天然支持多步 `peek(k)` 与 $O(1)$ 回滚。

---

## 3. 语法规则与强类型 AST Schema

### 3.1 核心声明原语与终结符绑定契约

所有顶层规则声明采用统一形态：`(kind Name ...)`（名称一律位于第 1 位置，可选元数据子句如 `(:ctx ...)`、`(@boundary ...)`、`(@layout-block ...)` 置于体首）：

| S 表达式表单 | 生成的 Rust 产物 | 语义说明 |
| ------ | ------ | ------ |
| `(node Name ...)` | 强类型 `struct Name` | 创建 CST 节点；显式带标签字段 `(field name Rule)` 生成类型安全的访问器方法（不引入 `:name Rule` 简写，保留 `:key val` 专用于命名参数）。未加标签的字面量与 `(tok ...)` 保留于 CST 供无损还原，不进入语义字段接口。 |
| `(choice Name ...)` | 强类型 `enum Name` | 透明分发（Transparent Wrapper），不在 CST 中产生额外中间层级节点。 |
| `(pratt Name ...)` | 表达式 `enum` + 运算符节点 `struct` | 声明式 Pratt 表达式块，分离 `(atom ...)` 与 `(prec ...)` 优先级表（`prefix`、`postfix`、`infix` 含 `:assoc left \| right \| none`），消除左递归。 |
| `(template name (Params...) ...)` | 编译期展开 / 泛型辅助函数 | 参数化文法模板（如 `(sep T Sep)`、`(delimited L T R)`），适合递归下降后端。 |

**终结符绑定与上下文软关键字契约**：
* **字符串字面量严格反查静态 `token`**：规则体中出现的固定文本字面量（如 `"{"`、`"def"`、`"if"`）在编译期严格反查 `lexer` 中已声明的对应固定文本 `token`（若不存在或存在多义声明则直接编译报错），**禁止隐式自动创建匿名 Token**，确保多 `mode` 无状态词法器完全可控。
* **一等上下文终结符 `(tok KIND "text")`**：除用于 `peek` 非消费前瞻外，可直接作为 `node` 序列内的消费项——要求当前 Token 同时满足类别为 `KIND` 且字节文本等于 `"text"` 并消费之；未包裹 `field` 时仅保留于 CST 供无损还原、不生成 AST 访问器。由此原生支持 Python 软关键字（`match`/`case`/`type`）及 `.lig` 自身表单关键字（如 `(tok SYMBOL "node")`、`(tok KEYWORD ":for")`），无需将其污染为词法层全局硬保留字。

### 3.2 字段基数与生成的 Rust 类型映射

* `(field name Ident)`（必选字段）→ `fn name(&self) -> SyntaxResult<Ident>`（区分语法错误缺失与合法省略，详见 03 §3）
* `(field ty (? Expr))`（可选字段）→ `fn ty(&self) -> Option<Expr>`
* `(field stmts (* Stmt))` / `(field stmts (+ Stmt))` → `fn stmts(&self) -> AstList<Stmt>`（惰性零分配迭代器，逐项产出 `SyntaxResult<Stmt>`）
* **可选列表自动展平**：当 `field` 规则为 `(? <ListRule>)`（如 `(field args (? (sep Expr "," :trailing true)))`）时，生成的访问器直接展平为 `fn args(&self) -> AstList<Expr>`（列表省略时返回空迭代器），不生成双层判空的 `Option<AstList<T>>`。

### 3.3 参数化文法模板（`template`）

支持跨模块 `(import ...)` 复用高阶语法组合；模板内的编译期条件展开统一使用 `when-ct`：

```lisp
;; 支持可选尾逗号的分隔列表
(template sep (Item Sep (:trailing bool false))
  :pub true
  Item (* Sep Item) (when-ct trailing (? Sep)))

(node CallArgs
  "(" (field args (? (sep Expr "," :trailing true))) ")")
```

---

## 4. 严格显式消歧机制

### 4.1 默认规则：静态 LL(1) 强制检查

在任意 `(choice ...)` 或局部 `(alt A B ...)` 分支中，编译器计算各分支的 FIRST（及可空分支的 FOLLOW）集合：
* 集合互斥 → 生成 $O(1)$ `match current_token` 分发表；
* 集合相交 → 编译期报错，输出冲突 Token 集合与两条推导路径。

### 4.2 显式固定前瞻：变参 `(peek pat0 pat1 ...)` 与前缀守卫合并

当需有限步前瞻（LL(k)）消歧时，在 `guard` 分支中使用变参前缀匹配 **`(peek pat0 pat1 ...)`**（按顺序匹配按需扫描的非 Trivia Token 流从当前偏移 0, 1, ... 起的连续位置；需跳过某位时用 `_` 占位，如 `(peek _ COLON)`）。每个模式支持固定字面量（反查静态 `token`）、`TokenKind` 及上下文终结符 `(tok KIND "text")`（底层做 $O(1)$ 字节切片比对，支持 Python 软关键字与 `.lig` 表单分发）：

```lisp
(choice Stmt
  ;; 区分带标签语句 "label: for ..." 与普通表达式语句
  (guard (peek IDENT COLON) LabeledStmt)
  ;; 软关键字前瞻示例（Python `type Alias = ...`）
  (guard (peek (tok IDENT "type") IDENT) TypeAliasStmt)
  ExprStmt)

;; 纯 S 表达式文法（如 .lig 自身）的 LL(2) 表单分发：
(choice TopItem
  (guard (peek "(" (tok SYMBOL "node"))   NodeDecl)
  (guard (peek "(" (tok SYMBOL "choice")) ChoiceDecl)
  (guard (peek "(" (tok SYMBOL "lexer"))  LexerDecl))
```

* **前缀守卫合并优化（`lignin-grammar-lower`）**：`guard` 分支按声明顺序先于默认 FIRST 表求值，保持 $O(n)$ 线性时间。降低器自动扫描 `choice` 中连续共享前导 Token 的 `guard` 序列（如上述以 `"("` 引导的 S-expr 表单分支），将其合并为单次外层 `match peek(0)` + 内层 `match peek_text(1)` 两级跳转表，消除线性 `if-else` 链开销。
* 针对 Python `match (x):`（匹配语句）与 `match(x)`（普通函数调用），先以 `(peek (tok IDENT "match"))` 触发线性 `MatchOrExprStmt` Cover Grammar（解析首项表达式后检查是否紧跟 `:` + 块体，是则经 `precede()` 归为 `MatchStmt`，否则归为 `ExprStmt`）。

### 4.3 显式局部试探回溯：`(try ...)`

仅针对需要任意长度前瞻的少数结构（如无关键字引导的箭头函数 `(a, b, c) => ...` vs 括号表达式 `(a, b, c)`）显式标出 `try`：

```lisp
(choice ExprOrLambda
  (try LambdaParams LambdaExpr)
  ParenExpr)
```

`try` 基于 24 字节全标量 `ParseCheckpoint` 实现零堆分配精确回滚（详见 03 §5.1）；编译器在构建期输出全部 `try` 点统计报告。

### 4.4 静态语法上下文标志（`:ctx`）与 Pratt 优先级块

针对控制流头部禁止特定表达式形态的语法（如 Go `if x == T {}` 禁止未加括号的 struct literal）与换行敏感续行控制（如 Python `allow-nl`），`.lig` 支持编译期有限值域的 `(:ctx ...)` 声明，并与 `pratt` 的 `(atom ...)` / `(prec ...)` 组合：

```lisp
(pratt Expr
  (:ctx (no-struct-lit bool false))
  (atom
    (guard (not no-struct-lit) StructLitExpr)
    IdentExpr
    ParenExpr)
  (prec
    (postfix 100 CallSuffix IndexSuffix)
    (prefix  90  UnaryOp "-" "!")
    (infix   50  :assoc left  MulOp "*" "/")
    (infix   40  :assoc left  AddOp "+" "-")
    (infix   30  :assoc none  CmpOp "==" "!=")))

;; 括号、下标与显式代码块内部必须重置 ctx 为默认值，保证 `if (T{}).Ok() {}` 合法
(node ParenExpr
  "(" (field inner (Expr :no-struct-lit false)) ")")

(node IfStmt
  "if" (field cond (Expr :no-struct-lit true)) (field body Block))
```

* **单 AST 类型不变量**：`(Expr :no-struct-lit true)` 与 `(Expr :no-struct-lit false)` 共享同一 Rust `Expr` 类型与 `SyntaxKind`；解析函数传入轻量 `u8` 位掩码参数，并同步固化至模板槽位元数据与 03 §1.1 `NodeHeader::ctx_hazard_mask()` 供 05 §4.3 守卫一使用。
* **作用域重置契约**：进入 `(...)`、`[...]` 或显式 `{ ... }` 等封闭定界子表达式时，文法显式重置 `:no-struct-lit false`。

### 4.5 Cover Grammar、赋值校验与 Go 关键消歧约定

针对任意深度赋值左值（如 Python `self.items[i].val, *rest = f()`、Go `a[i], b = f()`），使用线性 **Cover Grammar + 静态左值校验**：
1. 线性解析左侧通用表达式/表达式列表 `(field lhs ExprList)`；
2. 以 LL(1) 判定下一 Token 是否为赋值符（`=` / `:=` / `+=` 等）：命中则通过 `CompletedMarker::precede()` 包裹为 `AssignStmt`，否则包裹为 `ExprStmt`；
3. 在 `node` 体首通过 **`(@validate-lhs :field lhs :allowed (IdentExpr MemberExpr IndexExpr))`** 声明合法左值白名单，在 `TreeSink` 收口阶段线性校验并对非法左值（如 `1 + 2 = 3`）发射诊断。

#### Go 语法消歧约定

1. **Go `if` / `for` / `switch` 头部 Cover Grammar**：线性解析 `(field head (SimpleStmt :no-struct-lit true))`；若后跟 `;`，则绑定为 `init` 槽位并继续解析 `cond`；若直接遇 `{`，通过有界事件重塑（03 §5.1）将 `head` 校验并重包装为 `cond` 表达式。
2. **Go 1.18+ 泛型实例化 vs 索引/复合字面量（对齐 `go/parser` 策略）**：
   * 不在 `[` 内部凭 `map[`、`struct{`、`func(`、`interface{` 或裸 `<-` 直接硬切为 `TypeArg`（因为 `m[struct{ a int }{a: 1}]`、`arr[func() int { return 0 }()]`、`m[interface{}(x)]`、`m[<-ch]`、`m[[2]int{1, 2}]` 均为合法值表达式下标）。
   * 仅 `chan T` 与 `(peek ARROW KW_CHAN)` 的 `<-chan T`（且后不跟 `(` 类型转换时）属于纯类型前缀；其余形态在 `[` 内部一律由统一的 **`ExprOrType` Cover Grammar** 线性解析：
     * 类型前缀后紧跟 `{` 或 `(` 时自然转为值表达式；
     * 多参数列表出现 `,`（`f[A, B]`）归为 `IndexListExpr`；
     * 直接遇到 `]` 的单参数重叠形态产出 `IndexOrTypeArgsExpr`，交由 04 Scope Graph 按 `f` 的 `EntityKind` 完成语义裁决。
3. **Go 函数签名 `ParameterList` Cover Grammar（命名参数 vs 匿名类型列表）**：在 `( )` 内线性解析 `ParamOrTypeList` 各项（每项为单部件 `ExprOrType` 或双部件 `name Type`）。列表收口时，解析器在事件缓冲区内执行有界原地重塑（详见 03 §5.1）：若任一项含双部件，则将整张列表重分类为 `NamedParamList` 并校验前序省略类型的同组标识符；否则重分类为 `UnnamedTypeParamList`。最终交给 `TreeSink` 的事件流已完全定型，强类型 AST 仅暴露清晰的目标参数节点。

---

## 5. 语法内联契约注解与 Universal Trait 映射

### 5.1 增量边界、接口贡献与错误恢复注解

所有规则级注解均作为**节点/规则体首的元数据子句**书写（不套娃包裹字段本身，借 `:target` / `:field` 引用节点内具名字段）：

```lisp
(node FuncDef
  (@boundary :mode erased :target body :anchor name)
  (@contributes-interface)
  (@recover :until (KW_DEF KW_CLASS DEDENT) :consume false)
  "def" (field name IDENT) "(" (field params ParamList) ")" ":" (field body Suite))
```

* **`(@boundary :mode erased|interface-container :target <field> [:anchor <field>|(<f1> <f2> ...)])`**：声明块级增量重解析锚点，支持单字段或复合锚定键元组 `AnchorKeyTuple` 计算域分离 BLAKE3-64 `BoundaryId`（详见 03 §2.1）：
  * **`erased`**（默认，用于顶层函数体、类方法体、大型显式嵌套块）：向 Salsa `FileSkeletonInput` 提交时擦除为 `BoundaryStub`，确保函数体编辑触发零假脏物理隔离。
  * **`interface-container`**（用于类体 `ClassBody`、接口体、`impl` 块等对外签名容器）：在 `FileSkeletonInput` 中保留容器骨架本身（使其成员签名与类型字段对 `module_interface` 可见），同时将其内部方法体按 `erased` 擦除为 `BoundaryStub`；兼作父级路径锚点命名空间与 Tier 2 整块跳过边界。
  * **粒度约束**：`erased` 边界仅标注于顶层函数、类方法与显式多语句块；不为短小 Lambda（如 Python `lambda x: x + 1`）或单行内联闭包创建独立 Salsa `BoundaryBlockInput`，以控制边界总数与 Salsa Memo 元数据体积。
* **`(@contributes-interface)`**：仅配合 `(@boundary :mode erased ...)` 使用，标记会在块内产生对外接口副作用的边界（如含 `self.attr = expr` 的 Python 类方法）。L1 解析同步记录 1 bit 稀疏标记 `has_self_attr_write: bool` 至 `FileSkeletonInput`；仅当该位为 `true` 时，Layer 2b 才订阅 Layer 2a 的纯局部未决议提示摘要 `boundary_interface_summary` 并参与早停对比（详见 04、06）。
* **`(@recover :until (<TokenKind...>) [:consume false])`**：声明同步恢复集合，遇意外 Token 时包裹 `ERROR` 节点并向前跳过至同步集合或外层定界符。

### 5.2 编译期校验的 Universal AST Trait 映射

在 `.lig` 文件中直接编写 `(impl ...)` 表单将语言节点映射至跨语言标准 Trait（纯 S 表达式返回类型声明 `:ret`，不使用 `->` 或 `[...]`）：

```lisp
(impl FunctionDecl :for FuncDef
  (fn name   () :ret Identifier   (. self name))
  (fn params () :ret (List Param) (. self params))
  (fn body   () :ret Block        (. self body)))
```

编译器生成对应的 `impl lignin_std::traits::FunctionDecl for FuncDef`，并同步注册至会话无关 Datalog 事实表投影器。

---

## 6. `.lig` 编译器静态校验清单

所有 `.lig` 文法在由共享降低器 `lignin-grammar-lower` 产出 `CompiledGrammarIr`（详见 07）前，须通过以下 **8 项静态校验**：

1. **LL(1) 冲突校验**：未通过 `guard` / `peek` / `try` / `:ctx` / Cover Grammar 显式消歧的 FIRST/FOLLOW 冲突编译失败。
2. **左递归校验**：`node`、`choice` 与 `template` 展开图禁止直接或间接左递归（提示迁入 `pratt` 块）。
3. **词法模式完备性与无状态停机校验**：检测不可达 `mode`、DFA 零消费空匹配循环、`delimited` 定界符闭合合法性，以及所有 `(with-lex-mode <m> ...)` 引用目标的存在性；禁止任何隐式词法状态栈动作。
4. **虚拟 Token、布局块与隐式终结良构性校验**：校验所有 `(@layout-block ...)`、`(virtual ...)` 与 `(asi ...)` 引用的符号均已通过 `(virtual-token ...)` 声明且不与真实词法 Token 冲突；校验 `(@layout-block ...)` 体内未泄漏未重置的 `allow-nl = true` 上下文；校验循环内的 `(virtual ...)` 终结符不可连续零消费空转（强制与消费型语法项或状态翻转变迁配对）。
5. **模板展开终止性校验**：禁止递归调用 `template`，确保有限步终止。
6. **Universal Trait 契约校验**：校验 `(impl ...)` 中引用字段的存在性、类型兼容性与基数匹配。
7. **上下文标志有界性校验**：所有 `:ctx` 参数须为 `bool` 或有限静态枚举，保障解析器状态空间与 LL(1) 分发表编译期可判定。
8. **`(@boundary :mode erased ...)` 接口防泄漏校验**：静态分析 `module_interface` / `scope export` 规则依赖路径，禁止直接读取 `erased` 边界内部节点（须改用 `interface-container` 或 `(@contributes-interface)` 摘要）。
