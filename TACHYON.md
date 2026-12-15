# Tachyon

Tachyon 是 quickjs-oxide 的 fork。它保留 quickjs-oxide 的对象模型、GC、解释器、builtins 和 RegExp，并允许编译器把适合静态优化的函数生成 C 代码。AOT 代码经 C 编译器编译后与解释器一同进入同一个 Wasm，在 WNJR 中共享 runtime。

本文记录 Tachyon 的架构决策和实施边界。文中尚未实现的接口与组件均属于设计目标，不代表现有代码已经具备对应能力。

## 目标

- 使用 OXC 接收 TS、TSX、JS 和 JSX。
- 保留 quickjs-oxide 作为唯一 JS 运行时和通用解释器。
- 建立类似 Porffor 的类型推导、数值专用化和其他 AOT 优化，用于生成 AOT 代码。
- AOT 的目标语言是 C：Tachyon AOT IR 生成 C 源码，由 C 编译器编译为宿主或 Wasm 目标。
- AOT 代码通过内部 runtime ABI `tachyon_abi_v1` 直接操作 `oxide_core`（直传 64 位 `oxide_core::Value`、`RootStack` 与 shape/slot 快路径）；`tachyon-ffi` 则是面向外部 C 宿主的嵌入层（基于 slot table + `tachyon_val_release`），两者分层不混用。
- 同一条 AOT IR 也可以生成 NJVM IR，供 `njvm` / `wcc` 路径使用；`njvm` 与 `wcc` 是可选的第二目标，不是主链路。
- 将 quickjs-oxide runtime、编译器和全部预编译 AOT 静态链接为一个 Wasm，由 WNJR 执行。
- 解释器和 AOT 共享 JS 值、对象堆、闭包、异常语义和 GC。
- 不支持 AOT 的函数继续使用 bytecode 解释执行。

## 非目标

- 不重写 JS 对象模型、解释器或 GC。
- 不引入第二套 JS heap 或第二套 builtins。
- 不使用 wcc GC 或任何外部 GC 管理 quickjs-oxide 对象。
- 不引入第二套对象表示；AOT 生成的值和对象必须与解释器完全相同。
- 不实现函数中途退优化或栈上替换。
- 不要求所有 JS 函数都生成 AOT 代码。
- 不在运行时生成、加载或替换 AOT Wasm 模块。
- 不在没有性能数据时增加重编译、多层优化或多内存机制。

## 总体架构

```text
tachyon.wasm
  ├─ quickjs-oxide runtime
  │   ├─ 对象模型与 NaN-boxed values
  │   ├─ 非移动 GC
  │   ├─ builtins 与 RegExp
  │   ├─ bytecode 解释器
  │   ├─ 模块和函数描述符注册表
  │   └─ runtime ABI + linear memory
  ├─ OXC：TS/TSX/JS/JSX 前端
  ├─ Tachyon Stack IR + TachyonMetadata 与 AOT 编译器
  ├─ 全部预编译 AOT 函数
  └─ 内置 CodeUnit/AOT 编译缓存
```

quickjs-oxide、quickjs-oxide-regexp、OXC、Tachyon 编译器和全部预编译 AOT 代码位于同一个 `tachyon.wasm`，由 WNJR 执行。Tachyon 不依赖 Xmas.JS；宿主只提供 Tachyon 明确请求的系统能力。

## 编译管线

```text
TS / TSX / JS / JSX
        ↓ OXC
Tachyon Stack IR + TachyonMetadata
  ├─ 作用域、闭包和模块信息
  ├─ 源码位置与节点映射
  ├─ 类型推导
  ├─ 常量折叠
  ├─ 数值专用化
  └─ boxing / unboxing 提示
        ├──────────────────────┐
        ▼                      ▼
bytecode lowering        Tachyon AOT IR
        ↓                      ↓
quickjs-oxide CodeUnit      C 源码（主链路）
                               ↓
                           C 编译器
                               ↓
                   与 quickjs-oxide runtime 链接（宿主或 Wasm）
                               ╎
                               ╎ 可选第二目标
                               ▼
                           NJVM IR → njvm-link → Wasm
```

Stack IR + TachyonMetadata 是解释器和 AOT 的共同输入（见 `TACHYON_FRONTEND.md`）。编译器直接在 Tachyon runtime 内构建并验证 CodeUnit，不经过 host/guest 序列化。只有跨进程或磁盘缓存使用可移植编码。

不从 register bytecode 重建 CFG 和类型信息。bytecode-only 输入直接进入解释器。

## AOT 目标语言：C

AOT 走 C 路径，不走自研机器码后端。理由（和 Porffor 相同）：C 容易生成、容易调试、可移植到所有目标，并且避免了 LLVM 或 Cranelift 这类后端依赖。

- **生成的是文本 C 源码**，不是目标文件。目标代码的生成交给 C 编译器。
- **runtime 接口是内部 `tachyon_abi_v1`**，直接暴露 `oxide_core::Value` 原始 64 位编码、`RootStack`（mark/push/truncate）、shape 守卫/槽位读写与解释器回退入口，由独立生成的内部 C 头文件提供给 AOT 生成的 C 代码。面向外部 C 宿主的 `tachyon-ffi`（`include/tachyon.h`）经由 `engine::api::core` 槽表管理生命周期，不用于 AOT 热路径。
- **对象表示不变**。AOT 生成的值仍然是 quickjs-oxide 的 JS 值（NaN-boxed `uint64`），对象仍然是 runtime 堆上的对象。AOT 不定义第二套结构体布局，也不持有自己的堆。
- **编译参数固定包含 `-ffp-contract=off`**：JS 算术每一步都必须 round，不能允许 FMA 合并。
- **GC 有编译期总开关**（Porffor 的 `PORF_GC_ENABLED` 做法），便于在关闭 GC 时跑数值基准。

### Porffor 与 tsn：可借与不可借

Tachyon 的目标层更像 Porffor：类型推导只为数值专用化服务，不承担 soundness；不做退优化或栈上替换；不依赖重型编译器后端。

可以借 Porffor 的两条：

1. **站点 IC**：12 字直接映射（`shape & 3`）的缓存，只在循环内内联。
2. **通用属性 get/set 生成一个共享派发子函数**，而不是在每个调用点展开，省代码体积。

可以借 tsn 的两条：

1. **热循环复制快/慢两份循环体**（tsn `emit_c_fast.rs`）：把长度、缓冲区、类型检查提到循环外，循环体只有一份纯快路径；慢路径跳回普通循环体。不做重型全程序分析也能生效。
2. **形状访问手法**，见下一节。

### 对象访问：shape 常量与槽位常量

对象不变成 C struct。对象始终是 quickjs-oxide 的堆对象，AOT 只在访问它的代码里把 shape 和槽位下标变成编译期常量。三档按代价排：

1. **shape 守卫 + 常量槽位**：`if (o->shape == H_lit) return o->slots[常量];`，不命中跳现有通用属性路径。这是立刻能生效的一档。
2. **证明后去掉守卫**：需要有 points-to 证明才能到达这一档。
3. **函数入口一次 shape 检查**，之后整个函数体零检查。不需要投机式出口/恢复点。

现阶段不做 scalar replacement（把不逃逸局部对象拆成 C 局部变量）：虽然完全不逃逸的局部对象理论上可不入堆，但 tsn 实测收益上限仅 1.2%–3%，投入产出比偏低，当前优先保证堆对象零分叉与 shape/slot 快路径。

要走到第 1 档，先要把 bytecode 层散开的分配点合成一条：`OP_object` 加连续的 `OP_define_field`（非计算键）合为一条「对象字面量，键列表」的元信息记录，并给每个分配点一个字面量 shape 身份（同一字面量产生的对象共享同一个 shape）。

## 单 Wasm 构建与分发

Tachyon 以固定包构建和分发。构建期完成以下工作：

1. 将 quickjs-oxide runtime、OXC 和 Tachyon 编译器编译为 Wasm。
2. 将确定的 AOT 函数生成 C 源码，再用 C 编译器编译为 Wasm 目标。
3. 在构建期解析 AOT 对 runtime memory、对象操作、GC root、异常和解释器入口的引用。
4. 将 runtime 和全部 AOT 静态链接为 `tachyon.wasm`。
5. 将预编译 CodeUnit/AOT 缓存作为数据嵌入包内。

静态链接器负责函数与全局符号重定位、memory/table 合并、索引修正、导出冲突检查和起始函数处理。链接完成后，runtime 与 AOT 的调用是模块内调用，不需要宿主拼接 Wasm imports。

包发布后不在运行时追加函数或替换 AOT 代码。更新 AOT 时重新构建并分发整个 `tachyon.wasm`。

## 内存与所有权

整个 `tachyon.wasm` 使用一块共享线性内存。runtime 与 AOT 在构建期链接到同一内存，不创建独立 JS heap。

所有 JS 对象地址都属于 runtime memory。AOT 不拥有 JS 对象，也不能单独释放这些对象。对象生命周期统一由 quickjs-oxide GC 管理。

不使用 Wasm multi-memory。若未来实测证明内存隔离或容量确有必要，再单独评审该改动。

## Runtime ABI

Tachyon 导出稳定的 `tachyon_abi_v1` ABI。ABI 至少覆盖：

- JS 值类型检查和转换。
- 数值与 JS 值之间的 boxing/unboxing。
- 对象、数组和字符串分配。
- 属性读取、写入和删除。
- 函数调用和构造调用。
- 闭包环境读取和写入。
- GC root range 的 push/pop。
- 可恢复异常状态的返回和传播。
- 根据函数描述符进入解释器。

runtime 提供 ABI version 和 feature bits。新增能力通过新增导出和 feature bit 提供；破坏性修改升级 ABI 版本。

ABI 只使用明确的 Wasm 标量、共享内存地址和稳定句柄，不暴露 Rust 类型布局，也不传递 Rust 引用、Rust 生命周期或宿主裸指针。构建期静态链接不得绕过这些约定直接依赖 Rust 内部布局。

### GC rooting

quickjs-oxide GC 不知道 AOT 栈中的活值。AOT 编译器必须在所有可能分配、触发 GC 或调用其他 JS 函数的位置保持正确 root。

统一使用显式 root range：

```text
保存活 JS 值
→ root_push
→ 调用 runtime helper
→ 读取结果
→ root_pop
```

AOT 中证明不会逃逸且不需要跨 GC 点保存的数值可以保留为未装箱的 i32、i64 或 f64。

### 异常协议

普通 JS 异常不得统一转换为 Wasm trap。runtime helper 返回可检查的成功或失败状态，AOT 按当前函数的异常路径传播。

不支持完整异常语义的函数不生成对应 AOT 路径，直接从函数入口进入解释器。

## 函数描述符与回退

每个可执行 JS 函数具有统一描述符，包含：

- CodeUnit 和 bytecode entry。
- 可选 AOT entry。
- 参数和闭包环境布局。
- AOT 能力标志和所需 guard。
- 调试和源码位置映射。
- 所属模块和生命周期信息。

函数调用采用统一选择规则：

- 存在 AOT entry 且 guard 成立时进入 AOT。
- 不存在 AOT entry 或 guard 失败时，从函数入口进入解释器。
- 编译期发现不支持的动态情况时，不为该函数生成对应 AOT 路径。运行期 guard 在函数体产生副作用之前完成检查，不存在从任意 AOT 代码点恢复解释器寄存器的流程。

guard 失败的函数保留解释器路径并记录 miss。当前设计不自动重编译，也不做栈上替换；出现明确性能问题后再评估这些机制。

## 动态代码

`eval` 和 `Function` 与静态代码使用相同的 guest 内编译管线：

```text
source → OXC → Tachyon Stack IR + TachyonMetadata → CodeUnit → interpreter
```

动态代码不请求 host 编译，也不产生同步 hostcall。动态代码和新加载的 JS 只生成 CodeUnit，不生成 AOT Wasm。构建包时已确定的静态函数可以同时具有 CodeUnit 和 AOT entry。

## 包与模块生命周期

`tachyon.wasm` 是不可变执行包。全部 AOT entry 在包构建时确定，与 runtime 具有相同的实例生命周期。运行时没有 AOT 模块加载、卸载、引用计数或原子替换流程。

runtime 持有 JS 模块注册表和函数描述符注册表。解释器与 AOT 通过稳定 ID 引用函数。新加载或动态编译的 JS 模块只注册 CodeUnit 数据，其函数描述符不包含新的 AOT entry。

JS 模块数据加载流程为：

```text
编译 → 验证 → 注册 → 发布
```

验证失败的模块不进入可见注册表。JS 对象和可回收模块数据由 runtime 的所有权规则与 GC 管理。

## 缓存与失效

编译缓存使用可移植编码。构建期 AOT 缓存和运行时 CodeUnit 缓存使用同一套失效键，缓存键包含：

- 源码内容 hash。
- Tachyon 编译器版本。
- runtime ABI 版本。
- 编译选项。
- 影响编译结果的依赖版本。

缓存同时保存模块元数据、函数描述符映射和源码位置映射。加载缓存时重新验证格式、ABI 和函数签名。预编译缓存可以嵌入 `tachyon.wasm`；运行时缓存只包含数据，不包含可执行 Wasm 代码。

源码或依赖变化产生新的缓存键。需要更新 AOT 或内置缓存时，构建系统重新生成完整 `tachyon.wasm`。运行时新增 CodeUnit 缓存不修改现有 AOT entry。

## 各组件职责

### quickjs-oxide

保留：

- NaN-boxed JS values。
- 对象、shape、字符串和闭包。
- 非移动 GC。
- register CodeUnit 和解释器。
- builtins。
- RegExp 和 Unicode 数据。

新增：

- guest 内 CodeUnit 构建与验证。
- 稳定的 runtime ABI。
- AOT root range 和函数描述符支持。
- JS 模块注册表和缓存验证。
- WNJR/Wasm 运行所需导出。

### OXC / Tachyon compiler

实现：

- OXC AST → Tachyon Stack IR + TachyonMetadata。
- Stack IR → quickjs-oxide CodeUnit。
- 类型推导与优化。
- AOT IR → C 源码（主目标）；可选第二目标 NJVM IR。
- 模块、源码位置和 AOT/bytecode 对应信息。
- 动态代码的 guest 内编译。

#### OXC Frontend Test262 Verification & Implementation Status (2026-01-10)

OXC 前端通过 Test262 验证与 QuickJS baseline 完全一致：

**Focused Suite (6844 eligible variants):**
- Pass: 6814 / 6844 (99.56%)
- Fail: 30（与 QuickJS parser baseline 完全一致）

**已实现语义（~70% 核心 JS）：**
- 字面量 (number, string, boolean, null, undefined, bigint, regex, template literal)
- 变量声明与赋值 (var, let, const, assignment, compound assignment, update expression)
- 表达式 (binary, unary, logical, conditional, member, call, new)
- 控制流 (if-else, while, do-while, for, **for-in**, **for-of**, **switch**, break, continue)
- 函数 (function declaration, function expression, arrow function, return)
- 作用域与闭包 (block scope, function scope, closure capture)
- 对象与数组 (object literal, array literal, spread, computed property, method)
- 异常处理 (throw, **try-catch** with parameter binding, **try-finally** partial: exception paths work, return/break/continue need finally-stack)
- TS/JSX (type annotations, TSX elements via Transformer/Codegen)

**未实现语义（标注 oxc_unsupported，回退到 QuickJS parser fallback）：**
- Destructuring (array/object pattern matching in declarations, assignments, catch, for-in/of)
- Class definitions (class, constructor, methods, static, extends, super)
- Async/await (async function, await expression)
- Generator (generator function, yield expression, yield*)
- Async generator (async generator function, yield in async)
- For-await-of (for await...of async iteration)
- Modules (import, export, default export, namespace import, dynamic import)
- Labeled statements (label: statement)
- With statement（已废弃语义）

**实现状态：**
- `src/engine/compiler/parser/oxc.rs`: 1408 行 OXC AST → Stack IR lowering
- For-in (76 lines), for-of (81 lines), switch (107 lines), try-catch (49 lines), try-finally (58 lines partial: exception path only) 已实现
- `oxc_unsupported!()` 宏自动标记未实现语义并回退，确保解释器正常工作
- 所有已实现语义通过 Test262 focused 验证，无回归

**下一步：**
1. Finally blocks (~80 lines)
2. Destructuring (~250 lines)
3. Class definitions (~350 lines)
4. Generator/async (~400 lines, needs runtime support)
5. Modules (~200 lines, needs architecture discussion)

完成后可删除 QuickJS parser fallback。

## 实施内容

- 完成 OXC AST → Tachyon Stack IR + TachyonMetadata → CodeUnit，覆盖作用域、闭包、控制流、异常、模块、generator 和 async。
- 冻结 `tachyon_abi_v1` 及共享内存布局。
- 实现 AOT IR → C 源码，并在构建期与 runtime 静态链接为单个 `tachyon.wasm`；NJVM IR 作为可选第二目标保留。
- 接入纯数值函数，再接入对象、字符串、属性、函数调用和闭包。
- 完成 root range、异常传播、函数级回退和固定包生命周期。
- 实现 CodeUnit/AOT 缓存及内容寻址失效。
- 根据基准数据扩大类型推导、数值专用化、直接调用、boxing 消除、shape guard 和内联的覆盖范围。

## 验证要求

所有相关改动至少运行：

- quickjs-oxide 现有单元测试。
- 相关 Test262 子集。
- 解释器与 AOT 差分测试。
- 解释器 → AOT、AOT → 解释器和嵌套调用测试。
- 异常跨执行方式传播测试。
- GC stress 与 root 生命周期测试。
- NaN、-0、Infinity、整数溢出和数值转换测试。
- 动态 eval/Function 的语义测试。
- JS 模块重复加载、缓存失效和固定包初始化测试。
- ABI version、feature bits 和损坏缓存验证测试。

不得仅以纯数值 benchmark 推断完整 JS 的 AOT 收益。runtime helper 调用和 root 管理成本必须计入基准。
