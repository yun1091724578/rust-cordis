//! 期望态走查、稳定行标（`stable_label`）与纯函数 diff 代数（从 `loader.rs` 拆分）。

use super::{interpolate_value, IsolateScope, RowDecision, RowScopes, RowSlot};
use crate::patch::Entry;
use cordis_core::{equal_except_volatile, split_path, Config, Ctx};
use std::collections::{HashMap, HashSet};

/// 一次对账的产物（M4-2 的 `SyncOutcome` 在 M4-3 长成了动作表）。
///
/// 每个字段都是**行标**列表：谁被挂了、谁被卸了、谁被换了实例、谁的配置被推进了、
/// 谁的 volatile 值被原地提交了、谁被监听者短路了、谁的更新被否决了、谁失败了。
/// `report.reconcile`（M4-6）就读它。
#[derive(Debug, Default, Clone)]
pub struct ReconcileOutcome {
    /// 本次**新**挂上的行（按期望态顺序）。
    pub mounted: Vec<String>,
    /// 本次卸下的行（按字典序，便于断言）。
    pub disposed: Vec<String>,
    /// 换实例的行（`name`/`inject`/`isolate`/`intercept` 或祖先隔离域变了）。
    pub replaced: Vec<String>,
    /// 只推进配置、没有重挂的行。
    pub updated: Vec<String>,
    /// **只差 volatile 字段**的行：值原地提交，实例没动（M4-5）。
    pub volatile: Vec<String>,
    /// 动作被 `loader/patch-context` 的监听者短路（尾链没跑到）。
    ///
    /// 只有 `Mount`/`Update` 会落在这里：它们的短路等于"什么都没发生"。`Replace` 的
    /// 短路意味着**旧实例已经卸下**（先卸后装），所以它进 [`Self::failures`]（O5b）。
    pub skipped: Vec<String>,
    /// `internal/update` 被否决（`UpdateOutcome::Vetoed`）⇒ 内存里记着、实例上没落地。
    pub lagging: Vec<String>,
    /// 逐行失败消息（`<label>: <原因>`，与装载失败通道同格式）。
    ///
    /// `Replace` 的失败分两档，文案必须能区分开（O5b）：
    /// - **artifact 预检失败**（O5b-2：写错 `name` / artifact 缺失、stage/open/ping 报错）⇒
    ///   拆卸根本没发生，文案写"保留当前实例"；
    /// - 预检通过之后（`apply` 失败 / 被 `loader/patch-context` 短路）⇒ 旧实例已经卸下、
    ///   不回滚，文案写明"旧实例已卸下"。
    ///
    /// 后者与 HMR 路径上"保留当前实例"的错误文案含义正好相反，所以措辞不能共用。
    pub failures: Vec<String>,
}

impl ReconcileOutcome {
    /// 真的下手了几件事（日志与 `report.reconcile.applied` 用它）。
    pub fn applied(&self) -> usize {
        self.mounted.len()
            + self.disposed.len()
            + self.replaced.len()
            + self.updated.len()
            + self.volatile.len()
    }

    /// 什么都没发生（相等 ⇒ 空计划）。
    pub fn is_noop(&self) -> bool {
        self.applied() == 0
            && self.skipped.is_empty()
            && self.lagging.is_empty()
            && self.failures.is_empty()
    }
}

/// 对账的**动作表**（M4-3 规格 3）：期望态与现状之差。
///
/// 相等 ⇒ 不产生动作（没有 `Keep`：计划里只列"要动手的事"）。
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// 期望态里有、装载表里没有。
    Mount(String),
    /// 装载表里有、期望态里没有（移除 / 被禁用 / 决策失败）。
    Dispose(String),
    /// 只有 `config` 变了：`fiber.update(config, no_save=true)`，不重挂。
    Update { label: String, config: Config },
    /// **只差 volatile 路径**（M4-5）：把新值原地提交进引用，**不重挂**、
    /// 不发 `loader/partial-dispose`、不走 `loader/patch-context`。
    ///
    /// 之所以是独立动作而不是 `Update` 的一个标志：它对上层是**另一种事**
    /// （实例继续活着），报告与测试都要看得见这个区别。
    Volatile { label: String, config: Config },
    /// 身份或上下文变了（`name`/`inject`/`isolate`/`intercept`）：先预检、再卸、再装。
    ///
    /// 顺序是**决策 → 前移预检 → 拆卸 → 挂载**（O5b-2）：artifact 的 stage/open/ping
    /// 在旧实例还活着时跑完，预检失败就不拆（旧实例继续服务），预检通过才先卸后装。
    Replace(String),
}

/// 一行**派生挂载上下文的输入**：链上每层的 label + `isolate`/`intercept` 声明。
///
/// 它就是"挂载上下文"这个函数的自变量：只要它变了，行的 ctx 原型链就变了，
/// 已挂的实例必须换（本仓 `Replace` 的判据之一）。祖先的 `config`/`disabled`
/// **不在**这里——前者是子条目列表（对子行无影响），后者会以 Mount/Dispose 的形式出现在 diff 里。
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ScopeInput {
    pub(super) label: String,
    pub(super) isolate: Option<Config>,
    pub(super) intercept: Option<Config>,
}

/// 现在**应当**挂着的一行：叶子条目 + 稳定行标 + 派生挂载上下文 + 上下文输入。
///
/// group 行自己不挂载（只是容器），所以这里只有叶子行。
#[derive(Clone)]
pub(super) struct FlatRow {
    pub(super) label: String,
    pub(super) entry: Entry,
    /// 这一行的派生上下文（M4-1）：隔离域与 intercept 都已按祖先链叠加。
    pub(super) scope: Ctx,
    /// 派生上下文的自变量（M4-3 的 diff 用它判断"上下文变没变"）。
    pub(super) scope_inputs: Vec<ScopeInput>,
}

/// 派生上下文的自变量：链上每层的 label + `isolate`/`intercept` 声明。
pub(super) fn scope_inputs(chain: &[(String, Entry)]) -> Vec<ScopeInput> {
    chain
        .iter()
        .map(|(label, entry)| ScopeInput {
            label: label.clone(),
            isolate: entry.isolate.clone(),
            intercept: entry.intercept.clone(),
        })
        .collect()
}

/// 期望态计算阶段发现的一条行级决策问题类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DesiredIssueKind {
    DuplicateLabel,
    Interpolation,
}

/// 期望态计算阶段发现的一条行级决策问题。
pub(super) struct DesiredIssue {
    pub(super) label: String,
    pub(super) entry: Entry,
    pub(super) kind: DesiredIssueKind,
    pub(super) isolate: Option<IsolateScope>,
    pub(super) issue: String,
}

impl std::fmt::Debug for DesiredIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesiredIssue")
            .field("label", &self.label)
            .field("entry", &self.entry)
            .field("kind", &self.kind)
            .field("has_isolate", &self.isolate.is_some())
            .field("issue", &self.issue)
            .finish()
    }
}

/// 为决策问题分配稳定的 `failed_rows` 台账键（重复 label 使用独立键避免被首行 Mount 误清）。
pub(super) fn assign_issue_keys(issues: Vec<DesiredIssue>) -> Vec<(String, DesiredIssue)> {
    let mut dup_counts: HashMap<String, usize> = HashMap::new();
    issues
        .into_iter()
        .map(|issue| {
            let key = match issue.kind {
                DesiredIssueKind::Interpolation => issue.label.clone(),
                DesiredIssueKind::DuplicateLabel => {
                    let count = dup_counts.entry(issue.label.clone()).or_insert(0);
                    *count += 1;
                    if *count == 1 {
                        format!("{}#duplicate", issue.label)
                    } else {
                        format!("{}#duplicate#{}", issue.label, *count)
                    }
                }
            };
            (key, issue)
        })
        .collect()
}

/// 期望态计算的产物（M4-6 起把"休眠"也记下来：报告要回答"为什么没生效"）。
pub(super) struct Desired {
    pub(super) rows: Vec<FlatRow>,
    /// 逐行的问题：不是"禁用"，而是"我们**无法判断**该不该挂"（保留行声明以支持启动策略与上游关联）。
    pub(super) issues: Vec<DesiredIssue>,
    /// 当前**休眠**的叶子行标（自身或祖先的 `disabled` 求值为真）。组行不是"能挂的行"，不计。
    pub(super) disabled: Vec<String>,
}

/// 现状 vs 期望态 ⇒ 动作表。
pub(super) fn diff_rows(rows: &HashMap<String, RowSlot>, desired: &[FlatRow]) -> Vec<Action> {
    let wanted: HashSet<&str> = desired.iter().map(|row| row.label.as_str()).collect();
    let mut removed: Vec<String> = rows
        .iter()
        .filter(|(label, slot)| {
            matches!(slot, RowSlot::Mounted(_)) && !wanted.contains(label.as_str())
        })
        .map(|(label, _)| label.clone())
        .collect();
    removed.sort();
    let mut actions: Vec<Action> = removed.into_iter().map(Action::Dispose).collect();
    for row in desired {
        let record = match rows.get(&row.label) {
            Some(RowSlot::Mounted(record)) => record,
            Some(RowSlot::SelfDisposing { .. }) => continue,
            _ => {
                actions.push(Action::Mount(row.label.clone()));
                continue;
            }
        };
        let config = row.entry.config.clone().unwrap_or(Config::Null);
        if record.scope_inputs != row.scope_inputs
            || record.declared.name != row.entry.name
            || record.declared.inject != row.entry.inject
            || record.declared.isolate != row.entry.isolate
            || record.declared.intercept != row.entry.intercept
        {
            // 身份或上下文变了：本仓走 replace（正确性超集；上游不重挂，附录 A）。
            actions.push(Action::Replace(row.label.clone()));
        } else if record.config != config {
            // M4-5：**只差 volatile 路径** ⇒ 原地提交，不重挂。
            //
            // 这里的比较用**原始**配置（对应上游 `equalExceptVolatile(legacy.config,
            // this.options.config, schema)`）：声明是唯一依据——没声明的插件永远走
            // 普通更新。`!!js` 与默认值带来的差别留到执行期的"候选比较"再判。
            let volatile_only = record.volatile.as_ref().is_some_and(|paths| {
                let segments: Vec<Vec<String>> =
                    paths.iter().map(|path| split_path(path)).collect();
                equal_except_volatile(&record.config, &config, &segments)
            });
            if volatile_only {
                actions.push(Action::Volatile {
                    label: row.label.clone(),
                    config,
                });
            } else {
                actions.push(Action::Update {
                    label: row.label.clone(),
                    config,
                });
            }
        }
    }
    actions
}

/// 现在**应当**挂着的一组行——也就是"期望态"（M4-2；M4-3 的 `plan` 拿它做差异）。
///
/// 三条纪律：
/// 1. **整棵树都要走到**：`stable_label` 的序号是全局的，跳过（无论因为 disabled 还是
///    表达式）都会让编号与 [`find_by_label`] 漂移，回写就落到错误的行上；
/// 2. **label 只由结构决定**（P2-15）：`!!js`、`disabled` 都不参与编号；
/// 3. **disabled 现算**：每个叶子行用**自己的**派生 ctx 求值祖先链上的表达式
///    （上游 `entry.disabled` 的 getter 同理），于是上下文一变，下一次决策就变。
pub(super) fn desired_rows(
    entries: &[Entry],
    decision: &RowDecision<'_>,
    parent: &Ctx,
    scopes: &mut RowScopes,
) -> Desired {
    let mut walk = DesiredWalk {
        decision,
        parent,
        scopes,
        ordinals: HashMap::new(),
        seen: HashSet::new(),
        rows: Vec::new(),
        issues: Vec::new(),
        disabled: Vec::new(),
    };
    walk.visit(entries, &[]);
    Desired {
        rows: walk.rows,
        issues: walk.issues,
        disabled: walk.disabled,
    }
}

struct DesiredWalk<'a, 'b> {
    decision: &'a RowDecision<'b>,
    parent: &'a Ctx,
    scopes: &'a mut RowScopes,
    ordinals: HashMap<String, usize>,
    /// 已经出现过的行标：重复 `id` 会撞名（M4-3 之前会静默覆盖装载表记录）。
    seen: HashSet<String>,
    rows: Vec<FlatRow>,
    issues: Vec<DesiredIssue>,
    disabled: Vec<String>,
}

impl DesiredWalk<'_, '_> {
    fn visit(&mut self, entries: &[Entry], ancestors: &[(String, Entry)]) {
        for entry in entries {
            let label = stable_label(entry, &mut self.ordinals);
            // 重复 `id`（或 `id` 撞上生成的行标）必须**报出来**：装载表是 label → 记录，
            // 静默覆盖会让其中一行的实例变成无人认领的幽灵。重复出现的行**不挂载**，
            // 语义是"第一行获胜"，且问题进 `failures`/日志（strict 下整体失败）。
            if !self.seen.insert(label.clone()) {
                self.issues.push(DesiredIssue {
                    label,
                    entry: entry.clone(),
                    kind: DesiredIssueKind::DuplicateLabel,
                    isolate: None,
                    issue: "重复 label（两行解析成同一个行标识；请给它们不同的 id），已跳过该行"
                        .to_string(),
                });
                continue;
            }
            let mut chain: Vec<(String, Entry)> = ancestors.to_vec();
            chain.push((label.clone(), entry.clone()));

            // 组行自己不挂载：它的 `disabled` 会通过链传到每个后代（这是"组禁用"
            // 的全部机制——不需要逐个子行去改）。
            if entry.group {
                self.visit(&entry.children, &chain);
                continue;
            }

            // 派生上下文**先派生再决策**：链上的 `!!js` 表达式读的就是这一行的上下文
            // （上游 `this.evaluate(...)` 同理），所以决策不能没有它。
            let scope = self.scopes.scope_ctx(self.parent, &chain);

            // 派生 disabled：自己或任一祖先为真 ⇒ 这一行不挂。这是**正常状态**，不报错——
            // 但 M4-6 起要**记下来**（报告里点名休眠行：用户问的往往是"我配了它，为什么没生效"）。
            match self.decision.disabled(&chain, &scope) {
                Ok(true) => {
                    self.disabled.push(label);
                    continue;
                }
                Ok(false) => {}
                // 算不出来（子集外 / 语法错）⇒ 不挂载并逐行报出（fail loud 的落点）。
                Err(issue) => {
                    self.issues.push(DesiredIssue {
                        label,
                        entry: entry.clone(),
                        kind: DesiredIssueKind::Interpolation,
                        isolate: Some(scope.isolate.clone()),
                        issue,
                    });
                    continue;
                }
            }

            // `config` 位置的 `!!js`：**先算一遍**（M4-4b 的决策期预检）。
            //
            // 真正的求值发生在每行 fiber 自己的 `internal/config` 解析里（值要跟着上下文
            // 走、每次解析现算），这里算的这一遍只为了两件事：
            // ① 错误带**配置路径**（链上只有"这一行的配置"这一层信息）；
            // ② 算不出来的行**不挂**——挂了就是把原始标记喂给插件（正是 M1-4 消除的静默错误）。
            if let Some(config) = &entry.config {
                let path = format!("{label}.config");
                if let Err(issue) =
                    interpolate_value(config, &path, &scope, self.decision.evaluator)
                {
                    self.issues.push(DesiredIssue {
                        label,
                        entry: entry.clone(),
                        kind: DesiredIssueKind::Interpolation,
                        isolate: Some(scope.isolate.clone()),
                        issue,
                    });
                    continue;
                }
            }
            self.rows.push(FlatRow {
                label,
                entry: entry.clone(),
                scope,
                scope_inputs: scope_inputs(&chain),
            });
        }
    }
}

/// 行的**稳定 label**：有 `id` 用它，否则 `name#<序号>`（同名行的出现序）。
///
/// 这是 P2-15 的修复：原来的 `id ?? name` 会让**同名无 id 的多行互相覆盖**，
/// 装载表、回写、对账（plan/diff/stale_labels）随之全错。
///
/// **label 只由结构决定**（M4-2 修订）：早先"含未求值 `!!js` 的行不消耗序号"会让编号
/// 依赖求值结果（表达式行、禁用组的子树都会把它改掉），而 [`find_by_label`] 的走法
/// 一旦与之漂移，回写就落到错误的行上。现在两处都是"整棵树都走、按出现序编号"。
pub(super) fn stable_label(entry: &Entry, ordinals: &mut HashMap<String, usize>) -> String {
    if let Some(id) = &entry.id {
        return id.clone();
    }
    let counter = ordinals.entry(entry.name.clone()).or_insert(0);
    let label = format!("{}#{}", entry.name, *counter);
    *counter += 1;
    label
}

pub(super) fn find_by_label<'a>(entries: &'a mut [Entry], label: &str) -> Option<&'a mut Entry> {
    let mut ordinals = HashMap::new();
    find_by_label_into(entries, label, &mut ordinals)
}

/// 与 [`desired_rows`] **同一走法**的查找：同一个计数器语义、同样的遍历规则
/// （见 [`stable_label`]）。两处若漂移，回写就会落到错误的行上。
fn find_by_label_into<'a>(
    entries: &'a mut [Entry],
    label: &str,
    ordinals: &mut HashMap<String, usize>,
) -> Option<&'a mut Entry> {
    for entry in entries.iter_mut() {
        if stable_label(entry, ordinals) == label {
            return Some(entry);
        }
        if let Some(found) = find_by_label_into(&mut entry.children, label, ordinals) {
            return Some(found);
        }
    }
    None
}

/// 收集指定行（及其全部后代，当目标为组行时）的结构行标集合，与 `stable_label` 同序。
pub(super) fn collect_subtree_labels(entries: &[Entry], target: &str) -> HashSet<String> {
    fn visit(
        entries: &[Entry],
        target: &str,
        in_subtree: bool,
        ordinals: &mut HashMap<String, usize>,
        out: &mut HashSet<String>,
    ) {
        for entry in entries {
            let label = stable_label(entry, ordinals);
            let matched = in_subtree || label == target;
            if matched {
                out.insert(label);
            }
            visit(&entry.children, target, matched, ordinals, out);
        }
    }
    let mut ordinals = HashMap::new();
    let mut out = HashSet::new();
    visit(entries, target, false, &mut ordinals, &mut out);
    out
}

/// 与装载器同一套结构行标的一行（`id` 或 `name#N`）。
#[derive(Clone, Debug)]
pub struct LabeledEntry {
    pub label: String,
    pub entry: Entry,
}

/// 按装载器同一套走法生成叶子行标（组行本身不返回，但会消耗序号）。
///
/// `inspect` / `validate` 用它，避免“预览显示 `hello`、`status` 显示 `hello#0`”
/// 这种无法对应的漂移。重复 `id` 仍会得到相同 label；是否拒绝由解析/装载阶段裁决。
pub fn labeled_entries(entries: &[Entry]) -> Vec<LabeledEntry> {
    fn visit(
        entries: &[Entry],
        ordinals: &mut HashMap<String, usize>,
        out: &mut Vec<LabeledEntry>,
    ) {
        for entry in entries {
            let label = stable_label(entry, ordinals);
            if entry.group {
                visit(&entry.children, ordinals, out);
            } else {
                out.push(LabeledEntry {
                    label,
                    entry: entry.clone(),
                });
            }
        }
    }
    let mut ordinals = HashMap::new();
    let mut rows = Vec::new();
    visit(entries, &mut ordinals, &mut rows);
    rows
}

#[cfg(test)]
mod tests {
    use super::{
        assign_issue_keys, collect_subtree_labels, desired_rows, diff_rows, find_by_label,
        labeled_entries, scope_inputs, Action, DesiredIssue, DesiredIssueKind, FlatRow,
    };
    use crate::js::BuiltinJs;
    use crate::loader::{Mounted, RowDecision, RowOrigin, RowScopes, RowSlot};
    use crate::patch::{parse_entries, Entry};
    use cordis_core::{plugin_fn, App, Config, Inject, Plugin};
    use serde_json::json;
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;
    use std::sync::{Arc, Weak};

    fn leaf(name: &str) -> Entry {
        Entry {
            name: name.to_string(),
            ..Entry::default()
        }
    }

    fn mounted_slot(
        app: &App,
        declared: Entry,
        config: Config,
        scope_inputs: Vec<super::ScopeInput>,
        volatile: Option<Vec<String>>,
    ) -> RowSlot {
        let plugin: Arc<dyn Plugin> =
            plugin_fn("fake", Inject::default(), |_, _| Box::pin(async { Ok(()) }));
        RowSlot::Mounted(Box::new(Mounted {
            label: String::new(),
            origin: RowOrigin::Main,
            source: PathBuf::new(),
            staged: PathBuf::new(),
            fingerprint: None,
            config,
            inject: None,
            fiber: Weak::new(),
            scope: app.root.clone(),
            declared,
            scope_inputs,
            volatile,
            plugin,
            sha256: None,
            file_source: false,
        }))
    }

    #[test]
    fn stable_label_and_tree_walkers_stay_in_sync() {
        let mut entries = parse_entries(
            r#"
- name: alpha
- id: named-group
  name: group
  group: true
  disabled: true
  config:
    - name: alpha
    - id: explicit
      name: alpha
- name: alpha
"#,
        )
        .unwrap();

        let labels: Vec<String> = labeled_entries(&entries)
            .into_iter()
            .map(|row| row.label)
            .collect();
        // disabled 的 group 内的第一个 unnamed `alpha` 仍消耗 `alpha#1`，
        // 外面第二个 unnamed `alpha` 因此稳定编号为 `alpha#2`。
        assert_eq!(labels, vec!["alpha#0", "alpha#1", "explicit", "alpha#2"]);

        assert_eq!(
            find_by_label(&mut entries, "alpha#2").map(|e| e.name.as_str()),
            Some("alpha")
        );
        assert_eq!(
            find_by_label(&mut entries, "explicit").map(|e| e.name.as_str()),
            Some("alpha")
        );
        assert!(find_by_label(&mut entries, "missing").is_none());

        let subtree = collect_subtree_labels(&entries, "named-group");
        assert_eq!(
            subtree,
            HashSet::from([
                "named-group".to_string(),
                "alpha#1".to_string(),
                "explicit".to_string(),
            ])
        );
    }

    #[test]
    fn assign_issue_keys_separates_duplicate_labels_from_interpolation() {
        let issues = vec![
            DesiredIssue {
                label: "dup".to_string(),
                entry: leaf("a"),
                kind: DesiredIssueKind::DuplicateLabel,
                isolate: None,
                issue: "dup 1".to_string(),
            },
            DesiredIssue {
                label: "dup".to_string(),
                entry: leaf("a"),
                kind: DesiredIssueKind::DuplicateLabel,
                isolate: None,
                issue: "dup 2".to_string(),
            },
            DesiredIssue {
                label: "bad-js".to_string(),
                entry: leaf("b"),
                kind: DesiredIssueKind::Interpolation,
                isolate: None,
                issue: "js error".to_string(),
            },
        ];
        let keys: Vec<String> = assign_issue_keys(issues)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(keys, vec!["dup#duplicate", "dup#duplicate#2", "bad-js"]);
    }

    #[test]
    fn desired_rows_handles_duplicates_disabled_groups_and_js_issues() {
        let entries = parse_entries(
            r#"
- id: same
  name: first
- id: same
  name: second
- id: off-group
  name: group
  group: true
  disabled: true
  config:
    - id: child-off
      name: sleeper
- id: bad-disabled
  name: broken
  disabled: !!js "nonexistentFn()"
- id: bad-config
  name: broken-cfg
  config:
    x: !!js "nonexistentFn()"
- id: ok-group
  name: group
  group: true
  isolate:
    svc: shared-realm
  config:
    - id: ok-leaf
      name: runner
      config:
        n: !!js "1 + 2"
"#,
        )
        .unwrap();

        let app = App::new();
        let evaluator = BuiltinJs;
        let decision = RowDecision {
            evaluator: &evaluator,
        };
        let mut scopes = RowScopes::default();
        let desired = desired_rows(&entries, &decision, &app.root, &mut scopes);

        let row_labels: Vec<&str> = desired.rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(row_labels, vec!["same", "ok-leaf"]);
        assert_eq!(desired.rows[0].entry.name, "first");
        assert_eq!(desired.rows[1].scope_inputs.len(), 2);
        assert_eq!(desired.rows[1].scope_inputs[0].label, "ok-group");
        assert_eq!(desired.disabled, vec!["child-off"]);

        let issue_summary: Vec<(&str, DesiredIssueKind, bool)> = desired
            .issues
            .iter()
            .map(|i| (i.label.as_str(), i.kind, i.isolate.is_some()))
            .collect();
        assert_eq!(
            issue_summary,
            vec![
                ("same", DesiredIssueKind::DuplicateLabel, false),
                ("bad-disabled", DesiredIssueKind::Interpolation, true),
                ("bad-config", DesiredIssueKind::Interpolation, true),
            ]
        );
    }

    #[test]
    fn diff_rows_produces_dispose_mount_replace_volatile_and_update() {
        let app = App::new();

        let mut rows = HashMap::new();
        rows.insert(
            "gone-b".to_string(),
            mounted_slot(&app, leaf("b"), Config::Null, vec![], None),
        );
        rows.insert(
            "gone-a".to_string(),
            mounted_slot(&app, leaf("a"), Config::Null, vec![], None),
        );
        rows.insert(
            "self-disposing".to_string(),
            RowSlot::SelfDisposing { ticket: 1 },
        );
        rows.insert(
            "unchanged".to_string(),
            mounted_slot(
                &app,
                leaf("same"),
                json!({"k": 1}),
                scope_inputs(&[("unchanged".to_string(), leaf("same"))]),
                None,
            ),
        );
        rows.insert(
            "replace-me".to_string(),
            mounted_slot(
                &app,
                leaf("old-plugin"),
                Config::Null,
                scope_inputs(&[("replace-me".to_string(), leaf("old-plugin"))]),
                None,
            ),
        );
        rows.insert(
            "volatile-me".to_string(),
            mounted_slot(
                &app,
                leaf("vol"),
                json!({"data": 1, "keep": "x"}),
                scope_inputs(&[("volatile-me".to_string(), leaf("vol"))]),
                Some(vec!["data".to_string()]),
            ),
        );
        rows.insert(
            "update-me".to_string(),
            mounted_slot(
                &app,
                leaf("upd"),
                json!({"data": 1, "keep": "x"}),
                scope_inputs(&[("update-me".to_string(), leaf("upd"))]),
                Some(vec!["data".to_string()]),
            ),
        );

        let make_desired = |label: &str, mut entry: Entry| -> FlatRow {
            entry.id = Some(label.to_string());
            let chain = vec![(label.to_string(), entry.clone())];
            FlatRow {
                label: label.to_string(),
                entry,
                scope: app.root.clone(),
                scope_inputs: scope_inputs(&chain),
            }
        };

        let mut unchanged = leaf("same");
        unchanged.config = Some(json!({"k": 1}));
        let mut volatile_entry = leaf("vol");
        volatile_entry.config = Some(json!({"data": 2, "keep": "x"}));
        let mut update_entry = leaf("upd");
        update_entry.config = Some(json!({"data": 1, "keep": "y"}));

        let desired = vec![
            make_desired("self-disposing", leaf("sd")),
            make_desired("mount-me", leaf("new")),
            make_desired("unchanged", unchanged),
            make_desired("replace-me", leaf("new-plugin")),
            make_desired("volatile-me", volatile_entry),
            make_desired("update-me", update_entry),
        ];

        let actions = diff_rows(&rows, &desired);
        assert_eq!(
            actions,
            vec![
                Action::Dispose("gone-a".to_string()),
                Action::Dispose("gone-b".to_string()),
                Action::Mount("mount-me".to_string()),
                Action::Replace("replace-me".to_string()),
                Action::Volatile {
                    label: "volatile-me".to_string(),
                    config: json!({"data": 2, "keep": "x"}),
                },
                Action::Update {
                    label: "update-me".to_string(),
                    config: json!({"data": 1, "keep": "y"}),
                },
            ]
        );
    }
}
