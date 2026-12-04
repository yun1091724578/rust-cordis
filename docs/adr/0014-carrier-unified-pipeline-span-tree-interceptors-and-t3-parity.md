# ADR 0014：载体无关的统一调用管线、Span 树、Fail-Closed 拦截器与 T3 对等边界

- **状态**：已接受（2026-12-04；分两阶段随 `rust-cordis` 底座架构整改落地）
- **日期**：2026-12-04
- **依据**：`docs/adr/0001-second-carrier.md`、`docs/adr/0005-trust-model-and-plugin-source-boundary.md`、
  `docs/adr/0006-public-api-stability.md`、`docs/adr/0009-rsi-deployment-substrate.md`、
  `docs/adr/0013-declarative-capabilities-unified-errors-and-call-cancellation.md`
- **决定摘要**：围绕“Agent 底座 + 模块化服务宿主 + RSI 部署观测地板”的真实下游负载，对 `rust-cordis` 底座做四个正交平面的整体架构整改，**不破坏 `0.2.0` 既有公开签名与 T2 ABI 布局，不新增 workspace crate，不引入外部三方依赖**：
  1. **平面一（内核自有 Call Span 树与统一调用管线）**：将 `call_id` / `parent_call_id` 作用域下沉至 `rust-cordis-core`（`current_call_id`、`enter_call_span`、`scope_call_span`），`ScopedTaskFuture`（`Ctx::spawn_scoped`）自动继承父 Span 与 `correlation_id`；T2 `rust-cordis-host` 移除私有 `CALL_SCOPE` 并统一复用内核 Span 作用域；`call_iface_with` 与 `call_iface_stream_with` 收口到同一预检/归因管线。
  2. **平面二（宿主可装配 Fail-Closed `CallInterceptor` 链）**：在 `App` 上提供 `add_call_interceptor`（`CallInterceptor::before_call` / `after_call`），支持顺序参数改写（`AllowWithArgs`）、结构化拒绝（`Deny(ErrorPayload)`）与同步/异步 panic 自动 fail-closed（`interceptor_panic`），在值调用与流式调用提供者执行前统一拦截，并与既有 `Store::set_call_auth_hook` 平滑共存。
  3. **平面三（T3 载体全对等流式与 Span 透传）**：`cordis-process/1` 线协议以 `"stream"` capability 增量扩展 `ReqStream`、`StreamCredit`、`StreamChunk`、`StreamEnd` 及 `call_id`/`parent_call_id` 透传；`ProcessService` 覆写 `call_stream` / `is_async_stream` / `stream_window`，实现与 T1 对等的信用背压流式执行，对未声明 `"stream"` 的旧 worker 自动降级为单元素值流。
  4. **平面四（显式 Fail-Closed 执行边界与 `ProcessLauncher`）**：为 `WorkerSpec` 增加 `SandboxPolicy`（`SandboxEnforcement::{Advisory, Strict}`）与可插拔 `ProcessLauncher`，在进程边界实现零依赖 OS 收窄（Windows Job UI 限制、Linux `PR_SET_NO_NEW_PRIVS`），严格遵循 ADR 0005：请求了当前平台未实现的能力时在 `Strict` 模式下启动前 fail-closed 拒绝，绝不静默降级或夸大隔离承诺。

---

## 1. 背景：从真实 Agent 负载暴露出的底座结构性短板

随着下游 `elfin` 跑通长程工具执行、并发 `spawn_scoped`、多轮 KV-Cache 与自主演化闭环，底座暴露出四类同根结构短板：

1. **Span 树归因仍由 `host` 独占**：`CALL_SCOPE` 仅存在于 `rust-cordis-host`（T2 边界），`crates/core` 的原生 T1 `call_iface` 与 `call_iface_stream` 恒记 `call_id = 0, parent_call_id = 0`，且 `Ctx::spawn_scoped` 不继承父 Span，导致 T1→T1、T1→T2、T1→T3 与并发子任务无法串成完整调用树。
2. **`call_iface_with` 与 `call_iface_stream_with` 预检重复且缺拦截扩展面**：两条路径各维护约百行重复预检，且仅有同步二元鉴权钩子（`CallAuthHook`），无法表达异步策略审批、参数改写（`AllowWithArgs`）或后置观测（`after_call`）。
3. **T3 载体缺少流式通道与 Span 透传**：`ExternService::call_stream` 已成为一等契约，但 `rust-cordis-process` 仅支持单次 `Req -> Res`，导致同一服务切到 T3 子进程后流式进度与背压退化，且远程调用丢失 `call_id` / `parent_call_id`。
4. **`WorkerSpec` 缺乏显式执行边界抽象与可插拔启动器**：`os_job` 仅覆盖进程树清理与内存/进程数上限，缺少表达文件系统/网络/提权收窄的 `SandboxPolicy` 契约与可审计降级/硬拒绝语义。

---

## 2. 决定

### 2.1 平面一：内核自有 Call Span 树与统一调用管线

- **作用域下沉内核**：`crates/core/src/trace.rs` 维护 thread-local `CURRENT_SPAN_ID`（与 `CALLER_UID` / `CORRELATION_ID` 同构，由零 `unsafe` RAII `CallSpanGuard` 在 `Drop` 时无条件恢复，安全穿过 `catch_unwind` 边界）。
- **与 T2 `dispatch_id` 空间天然隔离**：内核通过 `Store::alloc_native_call_id()` 分配带最高位标记（`1u64 << 63`）的非零 `call_id`，既与 T2 `dispatch_id` 严格互斥，又保证 `T1 → T2`、`T2 → T1`、`T1 → spawn_scoped → T1` 共享同一 `CURRENT_SPAN_ID` 栈顶。
- **零额外开销原则**：未安装 `TraceSink` 且未安装 `CallInterceptor` 时，热路径不分配 `call_id`（`call_id = 0`）、不包裹额外 poll 作用域。

### 2.2 平面二：Fail-Closed `CallInterceptor` 链

- **安装入口收敛于 `App::add_call_interceptor`**：沿用 ADR 0009 `set_trace_sink` 口径，不挂在公开 `Store` 上，防止进程内插件篡改或绕过拦截器。
- **执行顺序与语义**：
  1. `Store::authorize_call`（既有 `CallAuthHook`）最先执行；
  2. 预检（服务解析、版本/方法检查、显式取消与生命周期校验）通过后，按注册顺序异步执行 `CallInterceptor::before_call`；
  3. 任一拦截器返回 `Deny(payload)`、`Err(payload)` 或发生同步/异步 poll panic，立即短路并返回结构化 `ErrorPayload`（不调用提供者，若开启 trace 则记入 `TraceRecord`）；
  4. 调用结算（无论 `Ok` / `Err` / 丢弃）后，按逆序执行 `CallInterceptor::after_call`（同样隔离 panic）。
  5. 对 T2（`AbiService`）调用，`CallInvocation.call_id` 为内核预分配标识而 `TraceRecord.call_id` 由宿主填写 `dispatch_id`；跨日志关联请以 `(parent_call_id, correlation_id, service, method)` 为准。

### 2.3 平面三：T3 载体流式对等与 Span 透传（Milestone 2）

- 通过 `WorkerHello.capabilities` 协商 `"stream"` 能力，保持 `cordis-process/1` 线协议向后兼容。
- 宿主仅在 `StreamCredit { id, credits }` 到达时由 worker 推进下一批 `StreamChunk`，彻底隔离慢消费者反压（流水线在飞缓冲上界为 `2 * window`：`StreamSink` 槽位 `window` + 在途信用 `window`）。

### 2.4 平面四：显式 Fail-Closed 执行边界与 `ProcessLauncher`（Milestone 2）

- `SandboxPolicy` 区分 `Advisory`（尽力收敛并报告真实生效能力 `SandboxCapabilities`）与 `Strict`（任一请求的收窄能力在当前 OS 未实现或被拒绝时启动前 fail-closed 失败），严禁静默欺骗。

---

## 3. 不承诺

- `CallInterceptor` 面向控制面拦截与审计，不替代进程/OS 级权限隔离；
- 本 ADR 不把 T2 `cdylib` 纳入流式或新拦截特性扩展（T2 保持冻结维护期）；
- 本 ADR 不宣称仅靠 `rust-cordis-process` 即可隔离任意不可信恶意代码（需叠加 ADR 0005 准入与 OS 级沙箱策略）。
