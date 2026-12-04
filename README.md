# cordis-rs

Cordis 的 Rust 实现：服务容器 + epoch 驱动的 fiber 生命周期 + 可逆 effect + 跨载体控制面与声明式装配。

## 定位与演进方向

本仓是**可信组件**的插件式服务运行时 / SDK，作为 **Agent 底座 + 单进程模块化服务宿主 + 自演进（RSI）部署与观测地板** 的共享内核；**不是**分布式网络微服务框架，也**不提供** OS 安全沙箱或无感状态迁移。支持契约与证据索引见 [`docs/support-contract.md`](docs/support-contract.md)。

- **共享内核（`rust-cordis-core`）**：服务组合、依赖树与声明式 `optional_inject`、生命周期与 `apply`/`drain`/`dispose` 三段停机预算、`Ctx::spawn_scoped`、正交控制面 `CallContext`（协作取消、`correlation_id`、宿主绑定身份）、单一 `TypeId` 结构化 `ErrorPayload` 与 `TraceSink`。
- **第一公民载体（T1 + T3）**：以 **T1（进程内原生组合）+ T3（`rust-cordis-process` 受监管子进程隔离）** 为主轴。`rust-cordis-process` 已按 [ADR 0001](docs/adr/0001-second-carrier.md) 边界上提为独立发布 crate（零改动 `core`/`abi`），并已在下游 `cordis-agent` 与仓内参考套件（`examples/modular-service-host`、`examples/rsi-substrate`）中落地。
- **T2（同进程 `cdylib` 装载 / HMR / 封存）**：进入**冻结维护期**——保留既有 C ABI 兼容与来源准入（[ADR 0005](docs/adr/0005-trust-model-and-plugin-source-boundary.md)），不再扩张新特性。
- **当前落地范围（`0.2.0`）**：`#[cordis::service]` 宏支持 `CallContext` 与 `#[stream]`、`rust-cordis-process` 独立 T3 载体（含可选 IO JSON Schema 校验、环境变量过滤、进程树回收与二进制 SHA-256 固定）、跨载体 `TraceRecord` 归因（含 `variant_sha256`），以及仓内 T3 双进程金丝雀与候选评估参考套件（`examples/rsi-substrate`）。

## 快速开始与门禁

```text
cargo test --workspace
cargo xtask ci
cargo xtask docs
cargo xtask matrix
cargo xtask inventory --check
cargo xtask arch
```

Windows GNU 工具链（非 ASCII 路径 / 本地离线缓存）请使用 `.\cargo.cmd`：

```powershell
.\cargo.cmd test --workspace --offline
.\cargo.cmd run --locked --offline -p xtask -- ci
```

## CLI 概览（`cordis-cli`，`publish = false`）

- `cordis inspect <config.yml> [--json] [--plugin-dir <dir>] --source-policy <allow-list.json> | --allow-unverified`
- `cordis status <config.yml> [--patch <file>]... [--plugin-dir <dir>] [--no-strict] [--json] --source-policy <allow-list.json> | --allow-unverified`（会短暂挂载并关闭）
- `cordis validate <config.yml> [--patch <file>]... [--plugin-dir <dir>] --source-policy <allow-list.json> | --allow-unverified`
- `cordis run <config.yml> [--patch <file>]... [--plugin-dir <dir>] [--no-strict] --source-policy <allow-list.json> | --allow-unverified`
- `cordis service <config.yml> --name <service-name> --source-policy <allow-list.json> | --allow-unverified`（Windows SCM）

生产宿主必须传 `--source-policy <allow-list.json>`（无策略默认拒绝）；`--allow-unverified` 仅限本地开发。

## 发布状态与文档索引

**`0.2.1` 已发布到 crates.io**：`rust-cordis-core`、`rust-cordis-abi`、`rust-cordis-macros`、`rust-cordis-host`、`rust-cordis-process`、`rust-cordis-sdk`（库名 `cordis`）。

- 支持契约与证据索引：[`docs/support-contract.md`](docs/support-contract.md)
- 平台实测矩阵快照：[`docs/platform-matrix.md`](docs/platform-matrix.md)
- 发布清单与 SemVer 红线：[`docs/release.md`](docs/release.md)
- 核心战略 ADR：
  - [ADR 0001](docs/adr/0001-second-carrier.md)：第二载体（T3 进程外演进接缝）
  - [ADR 0005](docs/adr/0005-trust-model-and-plugin-source-boundary.md)：信任模型与插件来源边界
  - [ADR 0006](docs/adr/0006-public-api-stability.md)：公开 API 稳定与 `0.2.0` 迁移边界
  - [ADR 0009](docs/adr/0009-rsi-deployment-substrate.md)：RSI 部署与观测地板
  - [ADR 0013](docs/adr/0013-declarative-capabilities-unified-errors-and-call-cancellation.md)：声明式能力、统一结构化错误与跨载体协作取消
  - [ADR 0014](docs/adr/0014-carrier-unified-pipeline-span-tree-interceptors-and-t3-parity.md)：载体无关的统一调用管线、Span 树、Fail-Closed 拦截器与 T3 对等边界

## 许可证

本项目采用 `MIT OR Apache-2.0` 双许可，详见 [`LICENSE-MIT`](LICENSE-MIT) 与 [`LICENSE-APACHE`](LICENSE-APACHE)。
