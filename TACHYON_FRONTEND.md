# Tachyon OXC 前端

Tachyon 使用 OXC 替换 quickjs-oxide 的 QuickJS 源码前端，但保留现有 Stack IR、register lowering、CodeUnit 和解释器。

前端不建立独立的结构化 HIR。OXC AST 直接翻译为 quickjs-oxide 现有 Stack IR，并附加 Tachyon 元信息。只有现有 Stack IR 无法表达的信息才需要扩展指令或 sidecar。

## 目标

- 支持 JS、TS、JSX 和 TSX。
- 复用现有 Stack IR 的指令、控制流、作用域、闭包、异常和 generator/async 表示。
- 复用现有 register lowering 和 CodeUnit 构建。
- 为 AOT 提供源码位置、类型、专用化和 guard 元信息。
- 保证 OXC 前端与 QuickJS 前端产生一致的 JS 语义。

## 编译链路

```text
source + SourceType
        ↓ OXC parser
OXC AST
        ↓ Tachyon frontend lowering
quickjs-oxide Stack IR + Tachyon Metadata
        ├─ 现有 register lowering → CodeUnit → interpreter
        └─ AOT lowering → NJVM IR
```

Tachyon Metadata 是 Stack IR 的 sidecar，通过稳定的指令、函数或节点 ID 关联，不改变解释器对 Stack IR 的读取方式。

## 前端结构

前端分为以下组件：

- `parse`：调用 OXC parser，返回 AST、诊断和 source type 信息。
- `semantic`：使用 OXC semantic 建立符号、引用和作用域信息。
- `lower`：把 OXC AST 和 semantic 信息翻译为现有 Stack IR。
- `metadata`：记录源码位置、OXC 节点映射和 AOT 分析结果。
- `validate`：检查 Stack IR 不变量、元信息引用和诊断覆盖。

前端不得引入另一套与 Stack IR 平行的语句、表达式和控制流 IR。

## OXC 输入与诊断

- 调用方显式提供 `SourceType`，或由模块加载层根据文件类型确定。
- 支持 JS、TS、JSX 和 TSX。
- 保留 OXC 的源码范围和诊断信息。
- 将诊断转换为 Tachyon 自己的错误类型，避免公共接口暴露 OXC allocator 生命周期。
- 不支持的语法必须产生明确诊断，不能静默省略节点。

## Stack IR lowering

lowering 直接调用现有 Stack IR 构建逻辑，覆盖：

- 字面量和表达式。
- 变量声明、赋值和引用。
- 一元、二元和逻辑运算。
- block、条件和循环。
- 函数声明、函数表达式、参数和返回。
- 对象、数组、模板字符串和可选链。
- 作用域提升、词法绑定和闭包捕获。
- `break`、`continue`、`switch` 和标签。
- `throw`、`try/catch/finally`。
- class、field 和 private name。
- `import/export`。
- generator、async 和 `for await`。

优先复用现有 lowering 中的作用域、控制流和异常处理算法，不根据 OXC AST 重新发明一套语义规则。

## Tachyon 元信息

sidecar 至少支持以下信息：

- OXC source span 和节点 ID。
- Stack IR 指令与原始表达式、语句的对应关系。
- 函数、作用域和 binding 的稳定 ID。
- 推导类型和类型置信程度。
- 数值专用化提示。
- boxing/unboxing 提示。
- guard 条件。
- AOT 支持状态及不支持原因。

解释器忽略 AOT 专用信息。类型或 guard 信息不得改变未启用 AOT 时的执行结果。

## TypeScript

TypeScript 支持遵循运行期语义，不实现类型检查：

- 擦除类型标注、接口、类型别名和纯类型导入导出。
- 擦除类型断言和泛型参数。
- 保留并逐项实现具有运行期语义的 `enum`、`namespace`、参数属性和 decorator。
- 不根据 TypeScript 类型标注直接生成数值专用化。AOT 类型推导必须依据实际运行语义和 guard。

## JSX

JSX lowering 的目标和配置必须显式定义：

- automatic runtime 使用 `jsx/jsxs` 调用及 development 参数。
- classic runtime 使用配置的 factory 和 fragment。
- 保留 key、children、spread 和源码位置语义。

JSX lowering 输出普通 Stack IR 调用，不保留一套 JSX 专用运行时表示。

## 实现顺序

1. 接入 OXC parser、SourceType 和诊断转换。
2. 建立 Stack IR 与 Tachyon Metadata 的 ID 映射。
3. 实现第一个可执行切片：字面量、变量、一元/二元表达式、赋值、block、if、return、函数声明和调用。
4. 通过现有 register lowering 生成 CodeUnit，并在解释器中执行。
5. 加入 OXC semantic，完成作用域、binding 和闭包捕获。
6. 加入 TS 擦除和 JSX lowering。
7. 扩大控制流、异常、对象、class、模块、generator 和 async 覆盖。
8. 在稳定 Stack IR 上实现类型分析和 AOT sidecar，不引入独立 HIR。

第一个可交付切片必须贯通：

```text
OXC AST → Stack IR + Metadata → CodeUnit → interpreter
```

只生成 AST dump 或独立 HIR 不算完成前端链路。

## 验证

- OXC AST → Stack IR 单元测试。
- Stack IR 不变量和 Metadata ID 完整性检查。
- JS、TS、JSX、TSX fixture。
- OXC 前端与 QuickJS 前端的 CodeUnit/执行结果差分测试。
- 作用域、提升、闭包和控制流测试。
- 异常、generator 和 async 差分测试。
- 不支持语法和错误 Span 测试。
- 启用或忽略 AOT Metadata 时解释器结果一致性测试。
- 相关 Test262 子集。

## 当前实施状态（2026-12-02）

当前代码已建立 `tachyon-frontend` crate 和 `parser::oxc` 直接 lowering。JavaScript 不再默认回退到 QuickJS parser。`tachyon_frontend::with_ast` 在 allocator 和 Semantic 生命周期内把 OXC AST 交给引擎，`parser::oxc` 直接生成现有 `IrOp`。TS、JSX 和 TSX 先由 OXC Transformer 改写 AST，再由同一直接 lowering 生成 Stack IR，不经过 JavaScript Codegen 或 QuickJS parser。

已贯通并直接执行：

- 字面量、标识符、`this`、一元/二元/逻辑/条件/序列表达式。
- 简单赋值、前缀更新、成员读写、普通调用和构造调用。
- `var`/`let`/`const`、block、if、while、do-while、普通 for、break/continue。
- 函数声明、函数表达式、block/expression arrow、闭包捕获和普通 generator/yield。
- 密集数组、普通数据对象、throw 和无 finally 的 try/catch。
- OXC TS 运行期转换与 classic JSX factory。

尚未完成，因而会产生明确 Unsupported 诊断：class、模块、async/await、for-in/of、switch、finally、destructuring、可选链、模板、RegExp、BigInt、postfix update，以及其余未列语法。现有 `source_preserving_javascript_matches_interpreter_semantics` 和 `typescript_enum_namespace_and_parameter_properties_execute` 因 class 尚未实现而失败。当前实现尚未达到 QuickJS 前端 Test262 通过基线，不能把既有测试集中的回退通过数记作 OXC 直接 lowering 通过数。

验证结果：

- `cargo check --locked -p quickjs-oxide --features tachyon-frontend` 通过。
- `cargo test --locked -p quickjs-oxide` 通过，默认 QuickJS 前端无既有回归。
- `cargo clippy --locked -p quickjs-oxide -p tachyon-frontend --features tachyon-frontend --lib -- -D warnings` 通过。
- `cargo test --locked -p quickjs-oxide --features tachyon-frontend --test tachyon_frontend`：4/6 通过，两个 class fixture 失败。
- `cargo check --locked -p tachyon-frontend --target wasm32-unknown-unknown` 通过。
- `bash scripts/tachyon/test-wasm.sh` 通过，Xmas.JS/WNJR 实际输出 `WNJR OXC Parser + Semantic + TS lowering nodes=9`。
- 完整 Test262 差分尚未运行；当前已知语法缺口使验收目标尚未满足。

## 与 TACHYON.md 的关系

`TACHYON.md` 中的“Tachyon HIR”在本文中具体化为“quickjs-oxide Stack IR + Tachyon Metadata”。bytecode 和 AOT 使用同一份 Stack IR 及其 sidecar，不维护两套独立前端 IR。
