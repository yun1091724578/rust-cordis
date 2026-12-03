# ADR 0006：公开 API 稳定与 0.2 迁移边界

- **状态**：已接受（0.1 约束；2026-12-03 已接入 `cargo-semver-checks` CI 硬门禁，`#[cordis::service]` 的 `CallContext` / `#[stream]` 扩展已以非破坏方式落地 `0.1.x`，`0.2.0` 将打包 T3 进程载体与载体无关部署层、公开结构收口等破坏性升级）
- **日期**：2026-11-13（2026-12-03 同步 SemVer 门禁与 `0.2.0` 收口计划）
- **依据**：`docs/api-inventory.md`、`docs/support-contract.md`、`crates/host/tests/embedding_contract.rs`

## 1. 背景

`rust-cordis` 是插件式服务运行时 / SDK，不是 agent 产品，也不是网络微服务框架。
嵌入方需要稳定的公开构造入口，但 0.1 已经暴露了若干配置 DTO 的公开字段。
直接加 `#[non_exhaustive]` 或 builder 会让现有字面量构造在无迁移说明的情况下失效。

## 2. 0.1 决策

- `DispatchPolicy`、`HostLimits` 继续允许公开字面量构造。
- 为需要校验的配置增加**最小构造函数**，而不是 builder：
  - `LoaderConfig::new(path)`
  - `HostLimits::new(instances, dispatches, pending, streams) -> Result<Self, String>`
  - `DispatchPolicy::new(timeout_ms, outbound_timeout_ms)`
- `Capabilities` 已有私有 `schema` / `schema_error` 字段，外部本来就不能字面量构造；
  不再额外加 opaque 标记。
- `crates/host/tests/embedding_contract.rs` 故意固定 0.1 字面量构造契约：
  未来加 `#[non_exhaustive]` 会先让测试变红。
- 公开面以 `cargo xtask inventory --check` 为门禁；新增/删除受控入口必须同步
  `docs/api-inventory.md`。
- 公开 trait / 类型 / 函数签名的 SemVer 兼容性由 `.github/workflows/ci.yml` 的 `semver` job
  （`cargo semver-checks check-release`）守卫；`0.1.x` patch 版本禁止破坏性签名变更，
  需要破坏性升级时必须升至 `0.2.0` 并附带迁移说明。

## 3. 0.2 评估规则

不一次性把所有公开结构 opaque 化。逐类型判断：

1. **配置 DTO**（可序列化、可被嵌入方构造）：优先保留字面量构造；只增加校验构造函数。
2. **运行时句柄**（`LoadedPlugin`、`StagedFile`、loader state）：保持不透明。
3. **返回型诊断**（`Capabilities`）：字段只读即可；不承诺外部构造。
4. 只有当真实消费者需要“新增字段不破坏源码”时，才引入 `#[non_exhaustive]` 或 builder，
   并同时提供 0.1 → 0.2 迁移说明。

## 4. `0.2.0` 收口条件

`0.1.x` patch 版本严格由 CI `cargo-semver-checks` 守卫，不再破坏公有 trait/类型签名（其中 `#[cordis::service]` 对 `CallContext`、`#[stream]`、`trace_native_calls` 与 `stream_window` 的支持不破坏既有签名，已作为增量能力在 `0.1.x` 工作区落地）。
待**真实双消费者（`cordis-agent` + 最小模块化服务宿主实证）**验证完毕后，集中在一个 `0.2.0` 窗口打包以下演进：

1. T3 进程载体（`rust-cordis-process`）与载体无关的部署/金丝雀平面整理；
2. 0.1 遗留公开结构按 §3 规则收口（如 `#[non_exhaustive]` 或 builder）及移除 `0.1.x` 废弃入口；
3. 按需评估方法级异步流探测（如 `ExternService::is_async_stream` 现行服务级粒度的细化）。

发布 `0.2.0` 时必须同时提供 `0.1 → 0.2` 迁移说明与回归验证。

## 5. 不在本 ADR 范围

- ABI 前缀/结构变更；ABI 仍精确匹配。
- agent/model/SSE 协议；它们是仓外消费者证据，不进入核心公开面。
- 网络微服务、远程协议、多租户安全底座。

## 6. 验收

- `cargo xtask inventory --check` 通过；
- `cargo xtask docs` 通过；
- `cargo semver-checks check-release`（`.github/workflows/ci.yml` `semver` job）通过；
- `embedding_contract` 的公开构造/服务组合测试通过；
- 0.1 不因 `#[non_exhaustive]` 或 builder 产生静默破坏。
