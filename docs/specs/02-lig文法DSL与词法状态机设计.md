### 02 - .lig 文法 DSL 与词法状态机设计（End-State Spec）
**定位** ：`.lig` 是 Lignin 的静态声明式文法、词法状态机与强类型 AST Schema 定义语言，采用 **纯 S 表达式（Pure S-Expression）风格** ，与查询/重写语言 LigninQL（`.ligq`）共享同一套极简 Reader 词法，同时保持文法定义与查询逻辑的职责分离。

--------------------------------------------------------------------------------

#### 1. 核心设计原则与不变量
1. **文法即强类型 AST Schema** ：规则声明直接决定生成的 Rust 结构体（`struct`）、枚举（`enum`）与强类型字段访问器，不依赖运行时节点字符串匹配。
2. **原生上下文敏感词法** ：通过多模式词法状态栈（Lexer Modes）、有界动态定界符与单步惰性声明式 Token 流过滤器（`filter`），纯声明式覆盖缩进语言、字符串插值、即时定界字面量与自动分号插入，无需手写外部 `scanner.c`。
3. **源码字节无损不变量（Lossless Invariant）** ：Token 流过滤器不丢弃任何真实源码字符；被隐藏的真实 Token 降级为 Trivia（`as-trivia` / `demote-and-yield-virtual`），推导出的语法标记以 **零宽度虚拟 Token** 插入，保证 Red-Green 树拼接还原与源码字节级完全一致。
4. **显式消歧** ：默认强制静态 LL(1) 校验，避免 PEG 隐式顺序覆盖与无界回溯；非 LL(1) 冲突通过显式 `(guard (peek ...) ...)`、静态上下文标志 `:ctx`、线性 Cover Grammar 或局部 `(try ...)` 消歧。
5. **词法与过滤状态可快照** ：所有词法 Mode 栈与 `filter` 状态由受限值类型构成（编译期强制 `Clone + Eq + Hash`），单步惰性发射确保实时状态与解析游标逐 Token 对齐，支持块级增量切分与状态恢复。
6. **表面语法同构（Homoiconic S-Expr）** ：所有顶层表单、文法组合子、关键字参数（`:key val`）与注解均采用统一纯 S 表达式书写，使 Stage 0 引导前端与正式编译器得以经 `SExprView` 共享同一套完整表单解码器（详见 07 §3），彻底消除冻结 Stage-0 语法子集限制，同时完整保留 Stage 0 → Stage 1 → Stage 2 自举闭环与 `.lig` 无损格式化能力。

##### 1.1 表面词法契约（Reader Lexicon）与命名约定
1. **极简 Reader 词法** ：`.lig` 源码仅由以下 6 类词法单元构成，不使用 `[...]`、`{...}`、`->`、`::` 或中缀运算符（与 05 `LigninQL` 一致）：
   * **列表** ：圆括号 `(...)`；
   * **符号（Symbol）** ：表单头、标识符与规则名；
   * **关键字（Keyword）** ：以冒号引导的命名参数键（如 `:mode`、`:assoc`、`:no-struct-lit`）；
   * **字面量** ：双引号字符串 `"..."`、正则字面量 `#rx"..."` 及 **计数定界原始正则 `#rx#*"..."#*`** （如 `#rx#"..."#`、`#rx##"..."##`，由 `delimited` 词法原语支撑，免除引号/反斜杠二次转义与 `/` 词法歧义）、十进制整数、`true` / `false`；
   * **路径符号** ：模块路径使用 `/` 分隔（如 `std/traits`、`std/filters`）；
   * **注释** ：分号 `;` / `;;` 至行尾。
2. **命名风格与 Rust 映射** ：
   * 表单头、字段名、状态变量、关键字参数与注解统一采用 **`kebab-case`** （如 `at-line-start`、`no-struct-lit`、`@validate-lhs`、`@contributes-interface`）；
   * 语法规则、节点与类型名采用 **`PascalCase`** （如 `FuncDef`、`Expr`、`IndentFrame`）；
   * Token 类别与常量采用 **`UPPER_SNAKE_CASE`** （如 `IDENT`、`NEWLINE`、`ASI_TRIGGERS`）；
   * 代码生成期自动将 `kebab-case` 映射为 Rust `snake_case`（`-` → `_`）；全套架构文档正文中提及 `@boundary(erased)`、`@contributes_interface` 等记法时均视为对应 S 表达式注解的概念简称。
3. **三阶段条件表单严格隔离与一等上下文终结符（零符号重载）** ：
   * **编译期模板条件展开** ：`(when-ct <flag-expr> <item...>)`；
   * **解析期前瞻/上下文分支守卫** ：`(guard <pred> <branch>)`；
   * **运行时 `filter` 控制流** ：`(if <cond> <then> [<else>])`、`(cond (<test> <body...>) ... (else <body...>))` 与 `(begin <stmt...>)`；
   * **一等上下文终结符 `(tok KIND "text")`** ：同时用于 `peek` 非消费前瞻与 `node` 序列消费项，原生覆盖软关键字与上下文保留字，避免与带 `:ctx` 参数的规则调用 `(Expr :no-struct-lit false)` 发生头部歧义。

--------------------------------------------------------------------------------

#### 2. 三阶段词法与 Token 流管线（Lexer Pipeline）
源码字节流进入递归下降解析器前固定经过三个阶段：
```text
Source Bytes
   │
   ▼  [Stage 1: Raw Lexer (ASCII DFA + Unicode Class Trie + Mode Stack + Delimiter Matcher + Template META_VAR)]
Raw Token Stream
   │
   ▼  [Stage 2: Trivia Classification + TriviaFlags Layout Signals]
Core Token Stream (with Trivia & TriviaFlags preserved alongside)
   │
   ▼  [Stage 3: Single-Step Lazy Declarative Token Stream Filter Chain (`filter`)]
Filtered Token Stream (with Anchored Virtual Tokens & Demoted Trivia)
   │
   ▼
Recursive Descent + Pratt Parser ──► Red-Green Tree (Lossless CST)
```

##### 2.1 Stage 1：Raw Lexer（多模式状态栈 + Unicode 等价类 + 动态定界符 + 模板元变量）
* **确定性 DFA 与 Unicode 等价类两段式代码生成** ：每个 `mode` 编译为独立的确定性有限状态机，单字符吞吐无正则回溯：
  * **ASCII 快速路径（`0x00..=0x7F`）** ：编译为紧凑字节跳转表，保证核心词法吞吐。
  * **非 ASCII Unicode 压缩等价类表（Byte-Class / UCD-Trie）** ：面向 Python 3（PEP 3131）与 Go 等支持完整 Unicode 标识符（`XID_Start` / `XID_Continue`）的语言，将非 ASCII UTF-8 字符映射至编译期压缩等价类表后再查 DFA 转移，避免生成庞大的裸字节 DFA 代码。
* **状态栈动作** ：Token 规则可附带 `:push mode`、`:pop true`、`:switch mode`，支持任意深度嵌套（如 Python f-string、模板字符串、嵌套块注释 `/* /* */ */`）。
* **Mode 继承** ：支持 `(mode child :extends parent ...)` 复用并局部覆写父模式规则。
* **即时有界动态定界符（`delimited`）** ：原生支持即时成对定界的计数或标签字面量（如 `.lig` 自身的 `#rx#"..."#` 原始正则、Rust 原始字符串 `r###"..."###`、Lua 长字符串 `[==[...]==]`、Markdown 围栏代码块）：
```lisp
(lexer
  (mode default
    ;; 使用 .lig 自身计数定界原始正则 #rx#"..."# 免除引号二次转义
    ;; 捕获 # 数量并要求结束定界符精确匹配相同数量
    (token RAW_STR   (delimited :open #rx#"r(#*)""#   :close #rx#""$1"#))
    (token RAW_REGEX (delimited :open #rx#"#rx(#*)""# :close #rx#""$1"#))))
```
**边界限定** ：`delimited` 专指开定界符后立即进入字面量正文的语法；Ruby/Shell 等同行延迟消费的多行队列式 Heredoc（如 `foo(<<~A, <<~B)\n...\nA\n...\nB`）交由显式延迟队列词法模式或 Tier B 扩展处理。
* **模板预解析模式（`TemplateMode` 元变量词法注入）** ：所有由 `.lig` 生成的 Raw Lexer 内置可选模板模式。05 号重写引擎预解析原生代码片段模板（如 `(go-expr "$?client.Execute($?opts, $?sql)")`）时，Stage 1 在词法期直接识别无碰撞元变量前缀（默认 `$?ident`，可配置自定义 Sigil）并发射 `META_VAR` Token，交由解析器按槽位接纳。

##### 2.2 Stage 2：Trivia 声明与跨阶段布局信号（TriviaFlags）
`(trivia ...)` 声明的 Token（空格、注释、显式反斜杠续行符等）对语法规则透明，由 Red-Green 树构建器按 Leading / Trailing Trivia 归属无损保留。为向 Stage 3 `filter` 保留布局信息，Stage 2 为紧随其后的每个非 Trivia Token 附着只读 `TriviaFlags`：
* **`has-preceding-newline`** （Rust 侧 `has_preceding_newline`）：前导 Trivia 序列中是否包含物理换行（涵盖含至少一个换行的多行块注释 `/* \n */`，用于 Go ASI）。
* **`preceding-line-indent`** （Rust 侧 `preceding_line_indent`）：若当前 Token 是逻辑新行的首个非 Trivia Token（非 `NEWLINE` 本身），记录该行行首空白原始切片。空行与纯注释行中由 Stage 1 产出的 `NEWLINE` 传入 Stage 3，由 `PythonIndent` 基于 `at-line-start` 状态显式通过 `(as-trivia token)` 降级，从而准确区分空行/注释行换行与语句终结逻辑换行。

##### 2.3 Stage 3：单步惰性声明式 Token 流过滤器（filter）
`filter` 是运行在 Token 流上的 **单步惰性声明式有限状态转换器（Single-Step Lazy Token Stream Transducer）** ，Python 缩进块与 Go 自动分号插入均以标准库 `filter` 模块实现。

###### 四级分层分派优先级
`filter` 严格按**解析器每拉取 1 个 Token 执行 1 步（至多产出 1 个输出 Token）**驱动，无隐式多 Token 预读缓冲，每步按四级确定性优先级分派：
1. **特殊终结信号** ：`(on (VIRTUAL_BOUNDARY_END target-col-8) ...)` / `(on EOF ...)`。若执行 `(yield-virtual-* ...)`，不消费终结信号，立即返回该虚拟 Token 并冻结状态供 `LexStateSnapshot` 采样；下次拉取继续停留在同一信号上直至完成全部虚拟 Token 发射，随后消费 `EOF` 结束流。
2. **前置降级规则（`(demote :on <TokenKind> [:when <guard>] ...)`）** ：专用于直接降级为 Trivia 的真实 Token（空行/纯注释行换行、括号内换行、Go 物理换行），仅允许二选一动作：
   * `(as-trivia token)`：消费该真实 Token 降级为 Trivia，跳过 `before-emit` 并继续拉取下一输入 Token；
   * `(demote-and-yield-virtual token KIND)`：原子消费当前真实 Token 降级为 Trivia，并在其紧前（前一有效非 Trivia Token 行尾注释之后、本降级 Token 之前）发射 1 个零宽虚拟 Token `KIND`，本步结束。
3. **前置虚拟发射（`(before-emit [:when <guard>] ...)`）** ：对所有未被第 2 级降级的有效非 Trivia Token（包括行首 `(`、`[`、`{`）求值。若执行 `(yield-virtual-* ...)`，不消费当前真实 Token，立即返回该虚拟 Token 并冻结状态；下次拉取仍面对同一真实 Token 重新求值（自然支持多级 `DEDENT` 逐层步进弹出）。若未发射虚拟 Token，则落入第 4 级。
4. **具名消费规则与兜底（`(on <TokenPattern> [:when <guard>] ...)` → `(default ...)`）** ：仅在第 3 级未发射虚拟 Token 后执行，必须执行 `(emit token)` 消费并输出当前真实 Token。多 Token 匹配写作 `(any TOK_A TOK_B ...)`。

###### 受限状态类型与双锚点虚拟发射原语
* **允许的状态类型** （静态有界且 `Clone + Eq + Hash`）：`bool`、`u32`、`TokenKind`、`IndentFrame`（内置记录类型，含 `col-8: u32` 与 `col-1: u32` 两字段）、`(Stack u32)`、`(Stack TokenKind)`、`(Stack IndentFrame)`；固定常值列表采用 `(List T)` 与 `(list ...)` 构造；最大无符号 32 位常量写作 `max-u32`。
* **流操作与查询原语** ：
  * `(emit token)`：消费并输出当前真实 Token（仅允许在 `on` / `default` / `on EOF` 中使用）。
  * `(as-trivia token)`：消费并降级为 Trivia，跳过 `before-emit`（仅允许在 `demote` 中使用）。
  * `(demote-and-yield-virtual token KIND)`：原子降级真实 Token 并在其紧前锚定发射单个零宽虚拟 Token（仅允许在 `demote` 中使用）。
  * `(yield-virtual-at-token KIND)`：在 **当前真实 Token 起始字节偏移处** 发射零宽虚拟 Token（适用于 `INDENT`，行首空白与块首 Trivia 归属缩进块内部首条语句，与 `lex_range.start()` 对齐）。
  * `(yield-virtual-before-trivia KIND threshold-col-8)`：在前一个有效非 Trivia Token 的行尾结束处发射单个零宽虚拟 Token。对于非缩进类虚拟 Token（如 `NEWLINE`、`SEMI`），`threshold-col-8` 固定为 `max-u32`（不吞并前导注释行）；对于缩进类 `DEDENT`，`threshold-col-8` 传入 **本次弹出栈帧的 `col-8`** ，供 `TreeSink` 按严格递减阈值序列分层切分触发 Token 之前的多级内层注释行（详见 03 §1.3）。
  * `(emit-error msg)`：发射词法/布局诊断（不中断解析流）。
  * `(trivia-flags token)`：读取 Stage 2 附着的 `has-preceding-newline` / `preceding-line-indent`。
  * `(visual-cols-dual slice tab-width)`：按 CPython 双列宽算法计算并返回 `IndentFrame`（含 `col-8` 与 `col-1`），兼容合法混排并检出 `TabError`。
  * `(on (VIRTUAL_BOUNDARY_END target-col-8) ...)`：Tier 1 缩进块原位重解析专用单步边界结算钩子。

###### 标准库实例 A：Python 缩进过滤器（PythonIndent）
```lisp
(filter PythonIndent
  (state
    ;; CPython 双列宽栈（tabstop=8 与 tabstop=1），栈底恒为 (0, 0) 且严格递增
    (indents       (Stack IndentFrame) (list (IndentFrame :col-8 0 :col-1 0)))
    (paren-depth   (Stack u32)         (list 0)) ;; 栈式括号深度：隔离嵌套 f-string 表达式
    (at-line-start bool                true))    ;; 跟踪当前逻辑行是否已输出有效代码 Token

  ;; [Stage 2] 括号/f-string 隐式续行，以及空行/纯注释行的孤立 NEWLINE 降级为 Trivia
  (demote :on NEWLINE
          :when (or (> (stack-top paren-depth) 0)
                    (> (stack-len paren-depth) 1)
                    at-line-start)
    (as-trivia token))

  ;; [Stage 3] 单步惰性缩进结算：所有有效行首 Token（含行首 (, [, {）均先完成缩进结算
  (before-emit
    :when (and (= (stack-top paren-depth) 0)
               (= (stack-len paren-depth) 1)
               at-line-start)
    (if (has-line-indent token)
      (let ((top  (stack-top indents))
            (cols (visual-cols-dual (preceding-line-indent token) 8)))
        (let ((col-8 (. cols col-8))
              (col-1 (. cols col-1)))
          (cond
            ((> col-8 (. top col-8))
              (if (<= col-1 (. top col-1))
                (emit-error "inconsistent use of tabs and spaces in indentation"))
              (stack-push! indents cols)
              (yield-virtual-at-token INDENT))
            ((< col-8 (. top col-8))
              ;; 栈底恒为 0，col-8 < top.col-8 数学上保证 (stack-len indents) >= 2
              (let ((prev (stack-second-from-top indents)))
                (if (<= col-8 (. prev col-8))
                  (let ((popped (stack-pop! indents)))
                    (if (and (= col-8 (. prev col-8)) (!= col-1 (. prev col-1)))
                      (emit-error "inconsistent use of tabs and spaces in indentation"))
                    (yield-virtual-before-trivia DEDENT (. popped col-8)))
                  ;; 错位退缩进（prev.col-8 < col-8 < top.col-8）：
                  ;; 记录诊断并将当前栈顶原地收敛至 cols，不发射 DEDENT，直接落入 Stage 4；
                  ;; 保持 indents 严格递增、INDENT/DEDENT 全局配对守恒，且同错位列后续兄弟行零虚假 INDENT。
                  (begin
                    (emit-error "unindent does not match any outer indentation level")
                    (stack-set-top! indents cols)))))
            ((!= col-1 (. top col-1))
              (emit-error "inconsistent use of tabs and spaces in indentation")))))))

  ;; [Stage 4] 缩进结算完成后消费真实 Token 并更新括号栈与行首状态
  (on NEWLINE
    (set! at-line-start true)
    (emit token))

  (on FSTRING_EXPR_START
    (stack-push! paren-depth 0)
    (set! at-line-start false)
    (emit token))

  (on FSTRING_EXPR_END
    (if (> (stack-len paren-depth) 1) (stack-pop! paren-depth))
    (set! at-line-start false)
    (emit token))

  (on (any LPAREN LBRACK LBRACE)
    (stack-set-top! paren-depth (+ (stack-top paren-depth) 1))
    (set! at-line-start false)
    (emit token))

  (on (any RPAREN RBRACK RBRACE)
    (stack-set-top! paren-depth (saturating-sub (stack-top paren-depth) 1))
    (set! at-line-start false)
    (emit token))

  ;; [Stage 1] Tier 1 缩进块原位重解析单步结算钩子
  (on (VIRTUAL_BOUNDARY_END target-col-8)
    (cond
      ((not at-line-start)
        (set! at-line-start true)
        (yield-virtual-before-trivia NEWLINE max-u32))
      ((> (. (stack-top indents) col-8) target-col-8)
        (let ((popped (stack-pop! indents)))
          (yield-virtual-before-trivia DEDENT (. popped col-8))))))

  ;; [Stage 1] 文件末尾单步闭合
  (on EOF
    (cond
      ((not at-line-start)
        (set! at-line-start true)
        (yield-virtual-before-trivia NEWLINE max-u32))
      ((> (stack-len indents) 1)
        (let ((popped (stack-pop! indents)))
          (yield-virtual-before-trivia DEDENT (. popped col-8))))
      (else
        (emit token))))

  (default
    (set! at-line-start false)
    (emit token)))
```

###### 标准库实例 B：Go 自动分号插入过滤器（GoAutoSemi）
```lisp
(filter GoAutoSemi
  (state
    (prev-kind TokenKind NONE))

  (const ASI_TRIGGERS (List TokenKind)
    (list IDENT INT FLOAT IMAG RUNE STRING
          KW_BREAK KW_CONTINUE KW_FALLTHROUGH KW_RETURN
          INC DEC RPAREN RBRACK RBRACE))

  ;; [Stage 2] 显式物理换行触发 ASI：原子降级真实换行并在其紧前插入零宽虚拟分号
  (demote :on NEWLINE :when (in prev-kind ASI_TRIGGERS)
    (set! prev-kind SEMI)
    (demote-and-yield-virtual token SEMI))

  (demote :on NEWLINE
    (as-trivia token))

  ;; [Stage 3] 多行块注释 `/* \n */` 后的首个有效 Token：按 Go 规范触发 ASI
  (before-emit :when (and (. (trivia-flags token) has-preceding-newline)
                          (in prev-kind ASI_TRIGGERS))
    (set! prev-kind SEMI)
    (yield-virtual-before-trivia SEMI max-u32))

  ;; [Stage 1] 文件末尾无尾随换行时单步补齐虚拟分号
  (on EOF
    (if (in prev-kind ASI_TRIGGERS)
      (begin
        (set! prev-kind SEMI)
        (yield-virtual-before-trivia SEMI max-u32))
      (emit token)))

  (default
    (set! prev-kind (token-kind token))
    (emit token)))
```

###### 过滤器链组合
在 `grammar` 顶层通过 `pipeline` 声明启用顺序，支持多过滤器串联：
```lisp
(grammar python
  (pipeline PythonIndent))
```

--------------------------------------------------------------------------------

#### 3. 语法规则与强类型 AST Schema
##### 3.1 核心声明原语与终结符绑定契约
所有顶层规则声明采用统一形态：`(kind Name ...)`（名称一律位于第 1 位置，可选元数据子句如 `(:ctx ...)`、`(@boundary ...)` 置于体首）：
| S 表达式表单 | 生成的 Rust 产物 | 语义说明 |
| ------ | ------ | ------ |
| `(node Name ...)` | 强类型 `struct Name` | 创建 CST 节点；显式带标签字段 `(field name Rule)` 生成类型安全的访问器方法（不引入 `:name Rule` 简写，保留 `:key val` 专用于命名参数）。未加标签的字面量与 `(tok ...)` 保留于 CST 供无损还原，不进入语义字段接口。 |
| `(choice Name ...)` | 强类型 `enum Name` | 透明分发（Transparent Wrapper），不在 CST 中产生额外中间层级节点。 |
| `(pratt Name ...)` | 表达式 `enum` + 运算符节点 `struct` | 声明式 Pratt 表达式块，分离 `(atom ...)` 与 `(prec ...)` 优先级表（`prefix`、`postfix`、`infix` 含 `:assoc left \| right \| none`），消除左递归。 |
| `(template name (Params...) ...)` | 编译期展开 / 泛型辅助函数 | 参数化文法模板（如 `(sep T Sep)`、`(delimited L T R)`），适合递归下降后端。 |

**终结符绑定与上下文软关键字契约** ：
* **字符串字面量严格反查静态 `token`** ：规则体中出现的固定文本字面量（如 `"{"`、`"def"`、`"if"`）在编译期严格反查 `lexer` 中已声明的对应固定文本 `token`（若不存在或存在多义声明则直接编译报错），**禁止隐式自动创建匿名 Token**，确保多 `mode` 词法状态机完全可控。
* **一等上下文终结符 `(tok KIND "text")`** ：除用于 `peek` 非消费前瞻外，可直接作为 `node` 序列内的消费项——要求当前 Token 同时满足类别为 `KIND` 且字节文本等于 `"text"` 并消费之；未包裹 `field` 时仅保留于 CST 供无损还原、不生成 AST 访问器。由此原生支持 Python 软关键字（`match`/`case`/`type`）及 `.lig` 自身表单关键字（如 `(tok SYMBOL "node")`、`(tok KEYWORD ":for")`），无需将其污染为词法层全局硬保留字。

##### 3.2 字段基数与生成的 Rust 类型映射
* `(field name Ident)`（必选字段）→ `fn name(&self) -> SyntaxResult<Ident>`（区分语法错误缺失与合法省略，详见 03 §3）
* `(field ty (? Expr))`（可选字段）→ `fn ty(&self) -> Option<Expr>`
* `(field stmts (* Stmt))` / `(field stmts (+ Stmt))` → `fn stmts(&self) -> AstList<Stmt>`（惰性零分配迭代器，逐项产出 `SyntaxResult<Stmt>`）
* **可选列表自动展平** ：当 `field` 规则为 `(? <ListRule>)`（如 `(field args (? (sep Expr "," :trailing true)))`）时，生成的访问器直接展平为 `fn args(&self) -> AstList<Expr>`（列表省略时返回空迭代器），不生成双层判空的 `Option<AstList<T>>`。

##### 3.3 参数化文法模板（template）
支持跨模块 `(import ...)` 复用高阶语法组合；模板内的编译期条件展开统一使用 `when-ct`：
```lisp
;; 支持可选尾逗号的分隔列表
(template sep (Item Sep (:trailing bool false))
  :pub true
  Item (* Sep Item) (when-ct trailing (? Sep)))

(node CallArgs
  "(" (field args (? (sep Expr "," :trailing true))) ")")
```

--------------------------------------------------------------------------------

#### 4. 严格显式消歧机制
##### 4.1 默认规则：静态 LL(1) 强制检查
在任意 `(choice ...)` 或局部 `(alt A B ...)` 分支中，编译器计算各分支的 FIRST（及可空分支的 FOLLOW）集合：
* 集合互斥 → 生成 $O(1)$ `match current_token` 分发表；
* 集合相交 → 编译期报错，输出冲突 Token 集合与两条推导路径。

##### 4.2 显式固定前瞻：变参 `(peek pat0 pat1 ...)` 与前缀守卫合并
当需有限步前瞻（LL(k)）消歧时，在 `guard` 分支中使用变参前缀匹配 **`(peek pat0 pat1 ...)`** （按顺序匹配过滤后非 Trivia Token 流从当前偏移 `0, 1, ...` 起的连续位置；需跳过某位时用 `_` 占位，如 `(peek _ COLON)`）。每个模式支持固定字面量（反查静态 `token`）、`TokenKind` 及上下文终结符 `(tok KIND "text")`（底层做 $O(1)$ 字节切片比对，支持 Python 软关键字与 `.lig` 表单分发）：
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
* **前缀守卫合并优化（`lignin-grammar-lower`）** ：`guard` 分支按声明顺序先于默认 FIRST 表求值，保持 $O(n)$ 线性时间。降低器自动扫描 `choice` 中连续共享前导 Token 的 `guard` 序列（如上述以 `"("` 引导的 S-expr 表单分支），将其合并为单次外层 `match peek(0)` + 内层 `match peek_text(1)` 两级跳转表，消除线性 `if-else` 链开销。
* 针对 Python `match (x):`（匹配语句）与 `match(x)`（普通函数调用），先以 `(peek (tok IDENT "match"))` 触发线性 `MatchOrExprStmt` Cover Grammar（解析首项表达式后检查是否紧跟 `:` + 块体，是则经 `precede()` 归为 `MatchStmt`，否则归为 `ExprStmt`）。

##### 4.3 显式局部试探回溯：`(try ...)`
仅针对需要任意长度前瞻的少数结构（如无关键字引导的箭头函数 `(a, b, c) => ...` vs 括号表达式 `(a, b, c)`）显式标出 `try`：
```lisp
(choice ExprOrLambda
  (try LambdaParams LambdaExpr)
  ParenExpr)
```
`try` 基于事件流 Checkpoint 实现轻量回滚；编译器在构建期输出全部 `try` 点统计报告。

##### 4.4 静态语法上下文标志（`:ctx`）与 Pratt 优先级块
针对控制流头部禁止特定表达式形态的语法（如 Go `if x == T {}` 禁止未加括号的 struct literal），`.lig` 支持编译期有限值域的 `(:ctx ...)` 声明，并与 `pratt` 的 `(atom ...)` / `(prec ...)` 组合：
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
* **单 AST 类型不变量** ：`(Expr :no-struct-lit true)` 与 `(Expr :no-struct-lit false)` 共享同一 Rust `Expr` 类型与 `SyntaxKind`；解析函数传入轻量 `u8` 位掩码参数，并同步固化至模板槽位元数据与 03 §1.1 `NodeHeader::ctx_hazard_mask()` 供 05 §4.3 守卫一使用。
* **作用域重置契约** ：进入 `(...)`、`[...]` 或显式 `{ ... }` 等封闭定界子表达式时，文法显式重置 `:no-struct-lit false`。

##### 4.5 Cover Grammar、赋值校验与 Go 关键消歧约定
针对任意深度赋值左值（如 Python `self.items[i].val, *rest = f()`、Go `a[i], b = f()`），使用线性 **Cover Grammar + 静态左值校验** ：
1. 线性解析左侧通用表达式/表达式列表 `(field lhs ExprList)`；
2. 以 LL(1) 判定下一 Token 是否为赋值符（`=` / `:=` / `+=` 等）：命中则通过 `CompletedMarker::precede()` 包裹为 `AssignStmt`，否则包裹为 `ExprStmt`；
3. 在 `node` 体首通过 **`(@validate-lhs :field lhs :allowed (IdentExpr MemberExpr IndexExpr))`** 声明合法左值白名单，在 `TreeSink` 收口阶段线性校验并对非法左值（如 `1 + 2 = 3`）发射诊断。

###### Go 语法消歧约定
1. **Go `if` / `for` / `switch` 头部 Cover Grammar** ：线性解析 `(field head (SimpleStmt :no-struct-lit true))`；若后跟 `;`，则绑定为 `init` 槽位并继续解析 `cond`；若直接遇 `{`，通过有界事件重塑（03 §5.1）将 `head` 校验并重包装为 `cond` 表达式。
2. **Go 1.18+ 泛型实例化 vs 索引/复合字面量（对齐 `go/parser` 策略）** ：
   * 不在 `[` 内部凭 `map[`、`struct{`、`func(`、`interface{` 或裸 `<-` 直接硬切为 `TypeArg`（因为 `m[struct{ a int }{a: 1}]`、`arr[func() int { return 0 }()]`、`m[interface{}(x)]`、`m[<-ch]`、`m[[2]int{1, 2}]` 均为合法值表达式下标）。
   * 仅 `chan T` 与 `(peek ARROW KW_CHAN)` 的 `<-chan T`（且后不跟 `(` 类型转换时）属于纯类型前缀；其余形态在 `[` 内部一律由统一的 **`ExprOrType` Cover Grammar** 线性解析：
     * 类型前缀后紧跟 `{` 或 `(` 时自然转为值表达式；
     * 多参数列表出现 `,`（`f[A, B]`）归为 `IndexListExpr`；
     * 直接遇到 `]` 的单参数重叠形态产出 `IndexOrTypeArgsExpr`，交由 04 Scope Graph 按 `f` 的 `EntityKind` 完成语义裁决。
3. **Go 函数签名 `ParameterList` Cover Grammar（命名参数 vs 匿名类型列表）** ：在 `( )` 内线性解析 `ParamOrTypeList` 各项（每项为单部件 `ExprOrType` 或双部件 `name Type`）。列表收口时，解析器在 `Vec<Event>` 缓冲区内执行有界原地重塑（详见 03 §5.1）：若任一项含双部件，则将整张列表重分类为 `NamedParamList` 并校验前序省略类型的同组标识符；否则重分类为 `UnnamedTypeParamList`。最终交给 `TreeSink` 的事件流已完全定型，强类型 AST 仅暴露清晰的目标参数节点。

--------------------------------------------------------------------------------

#### 5. 语法内联契约注解与 Universal Trait 映射
##### 5.1 增量边界、接口贡献与错误恢复注解
所有规则级注解均作为**节点/规则体首的元数据子句**书写（不套娃包裹字段本身，借 `:target` / `:field` 引用节点内具名字段）：
```lisp
(node FuncDef
  (@boundary :mode erased :target body :anchor name)
  (@contributes-interface)
  (@recover :until (KW_DEF KW_CLASS DEDENT) :consume false)
  "def" (field name IDENT) "(" (field params ParamList) ")" ":" (field body Suite))
```
* **`(@boundary :mode erased|interface-container :target <field> [:anchor <field>|(<f1> <f2> ...)])`** ：声明块级增量重解析锚点，支持单字段或复合锚定键元组 `AnchorKeyTuple` 计算域分离 BLAKE3-64 `BoundaryId`（详见 03 §2.1）：
  * **`erased`** （默认，用于顶层函数体、类方法体、大型显式嵌套块）：向 Salsa `FileSkeletonInput` 提交时擦除为 `BoundaryStub`，确保函数体编辑触发零假脏物理隔离。
  * **`interface-container`** （用于类体 `ClassBody`、接口体、`impl` 块等对外签名容器）：在 `FileSkeletonInput` 中保留容器骨架本身（使其成员签名与类型字段对 `module_interface` 可见），同时将其内部方法体按 `erased` 擦除为 `BoundaryStub`；兼作父级路径锚点命名空间与 Tier 2 整块跳过边界。
  * **粒度约束** ：`erased` 边界仅标注于顶层函数、类方法与显式多语句块；不为短小 Lambda（如 Python `lambda x: x + 1`）或单行内联闭包创建独立 Salsa `BoundaryBlockInput`，以控制边界总数与 Salsa Memo 元数据体积。
* **`(@contributes-interface)`** ：仅配合 `(@boundary :mode erased ...)` 使用，标记会在块内产生对外接口副作用的边界（如含 `self.attr = expr` 的 Python 类方法）。L1 解析同步记录 1 bit 稀疏标记 `has_self_attr_write: bool` 至 `FileSkeletonInput`；仅当该位为 `true` 时，Layer 2b 才订阅 Layer 2a 的纯局部未决议提示摘要 `boundary_interface_summary` 并参与早停对比（详见 04、06）。
* **`(@recover :until (<TokenKind...>) [:consume false])`** ：声明同步恢复集合，遇意外 Token 时包裹 `ERROR` 节点并向前跳过至同步集合或外层定界符。

##### 5.2 编译期校验的 Universal AST Trait 映射
在 `.lig` 文件中直接编写 `(impl ...)` 表单将语言节点映射至跨语言标准 Trait（纯 S 表达式返回类型声明 `:ret`，不使用 `->` 或 `[...]`）：
```lisp
(impl FunctionDecl :for FuncDef
  (fn name   () :ret Identifier   (. self name))
  (fn params () :ret (List Param) (. self params))
  (fn body   () :ret Block        (. self body)))
```
编译器生成对应的 `impl lignin_std::traits::FunctionDecl for FuncDef`，并同步注册至会话无关 Datalog 事实表投影器。

--------------------------------------------------------------------------------

#### 6. .lig 编译器静态校验清单
所有 `.lig` 文法在由共享降低器 `lignin-grammar-lower` 产出 `CompiledGrammarIr`（详见 07）前，须通过以下 **8 项静态校验** ：
1. **LL(1) 冲突校验** ：未通过 `guard` / `peek` / `try` / `:ctx` / Cover Grammar 显式消歧的 FIRST/FOLLOW 冲突编译失败。
2. **左递归校验** ：`node`、`choice` 与 `template` 展开图禁止直接或间接左递归（提示迁入 `pratt` 块）。
3. **词法状态栈可达性与有界性校验** ：检测不可达 `mode`、无法 `:pop` 的死锁路径及零消费空匹配循环。
4. **`filter` 静态安全与单步动作隔离校验** ：状态字段须满足 `Clone + Eq + Hash`，每步路径至多产出 1 个输出 Token 且不丢弃真实 Token；`demote` 仅允许 `as-trivia` 或 `demote-and-yield-virtual`；`before-emit` 不消费真实 Token 且每路径至多 1 次 `yield-virtual-*`；`on` / `default` 必须执行且仅执行 1 次 `(emit token)`。
5. **模板展开终止性校验** ：禁止递归调用 `template`，确保有限步终止。
6. **Universal Trait 契约校验** ：校验 `(impl ...)` 中引用字段的存在性、类型兼容性与基数匹配。
7. **上下文标志有界性校验** ：所有 `:ctx` 参数须为 `bool` 或有限静态枚举，保障解析器状态空间与 LL(1) 分发表编译期可判定。
8. **`(@boundary :mode erased ...)` 接口防泄漏校验** ：静态分析 `module_interface` / `scope` export 规则依赖路径，禁止直接读取 `erased` 边界内部节点（须改用 `interface-container` 或 `(@contributes-interface)` 摘要）。
