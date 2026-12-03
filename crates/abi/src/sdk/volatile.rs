//! 插件侧 `volatile` 配置值管理（从 `sdk.rs` 拆分）。

use super::Json;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// 这个插件声明的 volatile 路径（编译期给定，见 [`super::build_plugin_with_volatile`]）。
static VOLATILE_PATHS: OnceLock<&'static [&'static str]> = OnceLock::new();

/// volatile 值的**当前副本**（M4-5）：与原生插件的 `ctx.volatile(path)` 对应——
/// 插件随取随读，不自己缓存；宿主通过 `OP_VOLATILE_APPLY` 原地更新它。
///
/// 键是实例句柄：同一个 cdylib 可以挂多个实例，每个实例必须读到自己那份配置。
static VOLATILE_VALUES: OnceLock<Mutex<HashMap<u64, HashMap<String, Json>>>> = OnceLock::new();

thread_local! {
    /// 当前线程正在为哪个实例执行插件代码。`volatile(path)` 没有实例参数，
    /// 只能靠这个作用域把"实例 1 的回调"和"实例 2 的回调"分开。
    static VOLATILE_OWNER: RefCell<Option<u64>> = const { RefCell::new(None) };
}

/// 进入一个实例的插件代码作用域；离开时恢复外层实例（回调可以重入）。
pub(super) struct VolatileOwner(Option<u64>);

impl VolatileOwner {
    pub(super) fn enter(owner: Option<u64>) -> Self {
        let previous = VOLATILE_OWNER.with(|current| current.replace(owner));
        Self(previous)
    }
}

impl Drop for VolatileOwner {
    fn drop(&mut self) {
        VOLATILE_OWNER.with(|current| *current.borrow_mut() = self.0);
    }
}

fn volatile_values() -> &'static Mutex<HashMap<u64, HashMap<String, Json>>> {
    VOLATILE_VALUES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn set_volatile_paths(paths: &'static [&'static str]) {
    let _ = VOLATILE_PATHS.set(paths);
}

pub(super) fn volatile_paths() -> &'static [&'static str] {
    VOLATILE_PATHS.get().copied().unwrap_or(&[])
}

/// 读一个声明的 volatile 值（M4-5）。
///
/// 与原生插件的 `ctx.volatile("data")` 同一个语义：**路径声明过就有值**，
/// 值会随 volatile-only 的配置更新在**不重挂**的前提下变化。
/// 没声明过 / 值还没到 / 不在该实例的插件代码里 ⇒ `None`（不猜、不给默认值）。
pub fn volatile(path: &str) -> Option<Json> {
    let owner = VOLATILE_OWNER.with(|current| *current.borrow())?;
    volatile_values()
        .lock()
        .unwrap()
        .get(&owner)?
        .get(path)
        .cloned()
}

/// 用**初始**配置播种某个实例的 volatile 值（`OP_APPLY` 里调用）。
pub(super) fn seed_volatile(owner: u64, config: &Json) {
    let mut store = volatile_values().lock().unwrap();
    let values = store.entry(owner).or_default();
    values.clear();
    for path in volatile_paths() {
        if let Some(value) = path_value(config, path) {
            values.insert((*path).to_string(), value);
        }
    }
}

/// 按点号路径取值（与内核 `cordis_core::path_value` 同一规则；插件侧只认对象键）。
fn path_value(config: &Json, path: &str) -> Option<Json> {
    let mut cursor = config;
    for segment in path.split('.').filter(|segment| !segment.is_empty()) {
        cursor = cursor.get(segment)?;
    }
    Some(cursor.clone())
}

/// 应用一次宿主推送给**某个实例**的 volatile 新值（`OP_VOLATILE_APPLY`）。
pub(super) fn apply_volatile(owner: u64, payload: &Json) -> Result<(), String> {
    let Some(list) = payload.get("paths").and_then(|value| value.as_array()) else {
        return Err("OP_VOLATILE_APPLY 的载荷缺少 paths".to_string());
    };
    let mut staged: Vec<(String, Json)> = Vec::with_capacity(list.len());
    for item in list {
        let Some(path) = item.get("path").and_then(|value| value.as_str()) else {
            return Err("OP_VOLATILE_APPLY 的 path 项缺少 path".to_string());
        };
        let value = item.get("value").cloned().unwrap_or(Json::Null);
        staged.push((path.to_string(), value));
    }
    let mut store = volatile_values().lock().unwrap();
    let values = store.entry(owner).or_default();
    for (path, value) in staged {
        values.insert(path, value);
    }
    Ok(())
}

/// 实例卸载时丢掉它的 volatile 副本。
pub(super) fn forget_volatile(owner: u64) {
    volatile_values().lock().unwrap().remove(&owner);
}
