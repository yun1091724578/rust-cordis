//! cordis-components：标准组件库。
//!
//! 组件在这里就是**普通 cordis 插件**：`app.plugin(组件::plugin(), config)`。
//! 目前只有一个，但它是骨架里的关键便利设施：
//!
//! - [`registry`]（M7，G7 的最小版）：具名槽位注册表——**换适配器 ≠ 重启所有依赖者**。
//!
//! 明确**不做**的（保持内核与组件库精简）：加权 broker（round-robin / least-loaded / drain）
//! 暂无真实消费者需求——"单键原地换值"与"稳定句柄"已被 [`registry`] 覆盖；
//! 日志面板 / 配置监视器 / 健康检查属于领域词汇，不进骨架。

// clippy 1.98 会把已经是 `const { … }` 的初始化器继续报成“可改为 const”。
#![allow(clippy::missing_const_for_thread_local)]

pub mod registry;
