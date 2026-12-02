//! 插件依赖计划：semver range 解析与候选选择。
//!
//! 这一层只做纯数据求解，不读写动态库、不执行插件。调用方先收集
//! [`PlanEntry`]，再用 [`resolve`] 得到每个服务键的唯一提供者；失败时
//! 一次性返回所有可读问题。装载器在**任何挂载之前**调用它：显式
//! `LoaderConfig.dependencyPlan` 走 [`PlanEntrySpec`]，缺省时则从各行的
//! sidecar `PluginManifest` 收集 `provides` / `requires`（`PluginSource::plan_entry`）。
//! `PluginDesc` 自述仍不参与求解。

use semver::{Version, VersionReq};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// 一个待装载插件的依赖声明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanEntry {
    pub id: String,
    pub version: Version,
    /// 服务键 → 该插件提供的版本。
    pub provides: BTreeMap<String, Version>,
    /// 服务键 → 该插件必需依赖的版本范围。
    pub requires: BTreeMap<String, VersionReq>,
    /// 服务键 → 该插件可选依赖的版本范围（无候选不报错，有候选时必须兼容）。
    pub optional_requires: BTreeMap<String, VersionReq>,
}

/// 配置里的依赖计划条目（**字符串形态**，直接来自 YAML/JSON）。
///
/// [`PlanEntry`] 里的版本是解析后的 `semver` 类型，没法直接反序列化；这一层保留
/// 原始字符串，再用 [`PlanEntrySpec::into_entry`] 一次性解析。解析失败时必须能
/// 指出**是谁的哪个字段**——配置错误最怕只得到一句 "invalid semver"。
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PlanEntrySpec {
    pub id: String,
    pub version: String,
    /// 服务键 → 该插件提供的版本（缺省为空）。
    #[serde(default)]
    pub provides: BTreeMap<String, String>,
    /// 服务键 → 该插件必需依赖的版本范围（缺省为空）。
    #[serde(default)]
    pub requires: BTreeMap<String, String>,
    /// 服务键 → 该插件可选依赖的版本范围（缺省为空；缺席不报错，存在提供者时校验兼容）。
    #[serde(default)]
    pub optional_requires: BTreeMap<String, String>,
}

impl PlanEntrySpec {
    /// 解析版本与范围；错误信息带上插件 id 与字段位置。
    pub fn into_entry(self) -> Result<PlanEntry, String> {
        let version = Version::parse(&self.version).map_err(|err| {
            format!(
                "插件 {} 的 version {:?} 不是合法 semver: {err}",
                self.id, self.version
            )
        })?;
        let mut provides = BTreeMap::new();
        for (key, value) in self.provides {
            let parsed = Version::parse(&value).map_err(|err| {
                format!(
                    "插件 {} 的 provides.{key} 版本 {:?} 不是合法 semver: {err}",
                    self.id, value
                )
            })?;
            provides.insert(key, parsed);
        }
        let mut requires = BTreeMap::new();
        for (key, value) in self.requires {
            let parsed = VersionReq::parse(&value).map_err(|err| {
                format!(
                    "插件 {} 的 requires.{key} 范围 {:?} 不是合法 semver range: {err}",
                    self.id, value
                )
            })?;
            requires.insert(key, parsed);
        }
        let mut optional_requires = BTreeMap::new();
        for (key, value) in self.optional_requires {
            let parsed = VersionReq::parse(&value).map_err(|err| {
                format!(
                    "插件 {} 的 optionalRequires.{key} 范围 {:?} 不是合法 semver range: {err}",
                    self.id, value
                )
            })?;
            optional_requires.insert(key, parsed);
        }
        Ok(PlanEntry {
            id: self.id,
            version,
            provides,
            requires,
            optional_requires,
        })
    }
}

/// 解析后的服务键 → 提供者。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedPlan {
    pub providers: BTreeMap<String, Provider>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provider {
    pub plugin: String,
    pub version: Version,
}

/// 解析所有插件的 provides / requires / optional_requires。
///
/// - 同一服务键同一版本被两个插件提供 ⇒ 歧义；
/// - `requires` 没有候选满足 range ⇒ 缺失；
/// - `optional_requires` 没有候选 ⇒ 允许缺席；一旦存在候选提供者，则必须满足 range；
/// - 多个候选满足时选最高版本；同版本多提供者仍是歧义；
/// - 插件 id + version 重复 ⇒ 错误。
pub fn resolve(entries: &[PlanEntry]) -> Result<ResolvedPlan, Vec<String>> {
    let mut errors = Vec::new();
    let mut seen = BTreeSet::new();
    let mut by_key: BTreeMap<String, Vec<Provider>> = BTreeMap::new();

    for entry in entries {
        if !seen.insert((entry.id.clone(), entry.version.clone())) {
            errors.push(format!("插件 {} {} 重复声明", entry.id, entry.version));
        }
        for (key, version) in &entry.provides {
            by_key.entry(key.clone()).or_default().push(Provider {
                plugin: entry.id.clone(),
                version: version.clone(),
            });
        }
    }

    for (key, providers) in &mut by_key {
        providers.sort_by(|a, b| b.version.cmp(&a.version).then(a.plugin.cmp(&b.plugin)));
        let mut reported = BTreeSet::new();
        for pair in providers.windows(2) {
            if pair[0].version == pair[1].version && reported.insert(pair[0].version.clone()) {
                errors.push(format!(
                    "服务键 {key} 的版本 {} 被多个插件提供：{} 和 {}",
                    pair[0].version, pair[0].plugin, pair[1].plugin
                ));
            }
        }
    }

    let mut reqs_by_key: BTreeMap<&str, Vec<(&PlanEntry, &VersionReq, bool)>> = BTreeMap::new();
    for entry in entries {
        for (key, req) in &entry.requires {
            reqs_by_key
                .entry(key.as_str())
                .or_default()
                .push((entry, req, true));
        }
        for (key, req) in &entry.optional_requires {
            reqs_by_key
                .entry(key.as_str())
                .or_default()
                .push((entry, req, false));
        }
    }

    let mut resolved = ResolvedPlan::default();
    for (key, reqs) in reqs_by_key {
        let Some(candidates) = by_key.get(key) else {
            for (entry, req, is_required) in reqs {
                if is_required {
                    errors.push(format!(
                        "插件 {} {} 需要 {key} {}，但没有提供者",
                        entry.id, entry.version, req
                    ));
                }
            }
            continue;
        };
        if let Some(provider) = candidates.iter().find(|provider| {
            reqs.iter()
                .all(|(_, req, _)| req.matches(&provider.version))
        }) {
            resolved.providers.insert(
                key.to_string(),
                Provider {
                    plugin: provider.plugin.clone(),
                    version: provider.version.clone(),
                },
            );
            continue;
        }
        // 没有单个候选能同时满足全部要求：分别报出无候选者或版本冲突，保留清晰诊断。
        let available = candidates
            .iter()
            .map(|provider| format!("{} {}", provider.plugin, provider.version))
            .collect::<Vec<_>>()
            .join(", ");
        let mut first_match: Option<&Provider> = None;
        for (entry, req, is_required) in reqs {
            let Some(provider) = candidates
                .iter()
                .find(|provider| req.matches(&provider.version))
            else {
                let kind = if is_required {
                    "需要"
                } else {
                    "可选需要"
                };
                errors.push(format!(
                    "插件 {} {} {kind} {key} {}，可用版本为 [{}]",
                    entry.id, entry.version, req, available
                ));
                continue;
            };
            if let Some(previous) = first_match {
                if previous.plugin != provider.plugin || previous.version != provider.version {
                    errors.push(format!(
                        "服务键 {key} 被解析到不同提供者：{} {} 与 {} {}",
                        previous.plugin, previous.version, provider.plugin, provider.version
                    ));
                }
            } else {
                first_match = Some(provider);
            }
        }
    }

    if errors.is_empty() {
        Ok(resolved)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        id: &str,
        version: &str,
        provides: &[(&str, &str)],
        requires: &[(&str, &str)],
    ) -> PlanEntry {
        entry_with_optional(id, version, provides, requires, &[])
    }

    fn entry_with_optional(
        id: &str,
        version: &str,
        provides: &[(&str, &str)],
        requires: &[(&str, &str)],
        optional_requires: &[(&str, &str)],
    ) -> PlanEntry {
        PlanEntry {
            id: id.to_string(),
            version: Version::parse(version).unwrap(),
            provides: provides
                .iter()
                .map(|(key, version)| (key.to_string(), Version::parse(version).unwrap()))
                .collect(),
            requires: requires
                .iter()
                .map(|(key, req)| (key.to_string(), VersionReq::parse(req).unwrap()))
                .collect(),
            optional_requires: optional_requires
                .iter()
                .map(|(key, req)| (key.to_string(), VersionReq::parse(req).unwrap()))
                .collect(),
        }
    }

    #[test]
    fn resolves_a_chain_and_picks_the_highest_version() {
        let entries = vec![
            entry("a", "1.0.0", &[("svc", "1.0.0")], &[]),
            entry("b", "1.0.0", &[("svc", "1.2.0")], &[]),
            entry("c", "2.0.0", &[], &[("svc", "^1.1")]),
        ];
        let plan = resolve(&entries).unwrap();
        assert_eq!(plan.providers["svc"].plugin, "b");
        assert_eq!(plan.providers["svc"].version, Version::new(1, 2, 0));
    }

    #[test]
    fn rejects_missing_and_unsatisfied_ranges() {
        let entries = vec![entry("c", "2.0.0", &[], &[("svc", "^2")])];
        let errors = resolve(&entries).unwrap_err();
        assert!(
            errors.iter().any(|error| error.contains("没有提供者")),
            "{errors:?}"
        );

        let entries = vec![
            entry("a", "1.0.0", &[("svc", "1.0.0")], &[]),
            entry("c", "2.0.0", &[], &[("svc", "^2")]),
        ];
        let errors = resolve(&entries).unwrap_err();
        assert!(
            errors.iter().any(|error| error.contains("可用版本")),
            "{errors:?}"
        );
    }

    #[test]
    fn rejects_duplicate_identity_and_ambiguous_same_version() {
        let entries = vec![
            entry("a", "1.0.0", &[("svc", "1.0.0")], &[]),
            entry("a", "1.0.0", &[("svc", "1.0.0")], &[]),
        ];
        let errors = resolve(&entries).unwrap_err();
        assert!(
            errors.iter().any(|error| error.contains("重复声明")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|error| error.contains("多个插件提供")),
            "{errors:?}"
        );
    }

    #[test]
    fn requires_can_be_satisfied_by_own_provides() {
        let entries = vec![entry("a", "1.0.0", &[("svc", "1.0.0")], &[("svc", "^1")])];
        let plan = resolve(&entries).unwrap();
        assert_eq!(plan.providers["svc"].plugin, "a");
    }

    #[test]
    fn plan_entry_spec_parses_yaml_and_converts() {
        let spec: PlanEntrySpec = serde_yaml::from_str(
            "id: a\nversion: 1.2.3\nprovides:\n  svc: 1.2.3\nrequires:\n  svc: \"^1.1\"\n",
        )
        .expect("合法的依赖计划条目必须能解析");
        let entry = spec.into_entry().expect("版本与范围都合法");
        assert_eq!(entry.id, "a");
        assert_eq!(entry.version, Version::new(1, 2, 3));
        assert_eq!(entry.provides["svc"], Version::new(1, 2, 3));
        assert!(entry.requires["svc"].matches(&Version::new(1, 9, 0)));
    }

    #[test]
    fn plan_entry_spec_defaults_provides_and_requires_to_empty() {
        let spec: PlanEntrySpec =
            serde_yaml::from_str("id: a\nversion: 1.0.0\n").expect("两个映射缺省为空");
        let entry = spec.into_entry().expect("只有 id/version 也是合法条目");
        assert!(entry.provides.is_empty());
        assert!(entry.requires.is_empty());
    }

    #[test]
    fn plan_entry_spec_rejects_invalid_versions_and_ranges() {
        let bad_version = PlanEntrySpec {
            id: "bad".into(),
            version: "1.0".into(),
            ..PlanEntrySpec::default()
        };
        let error = bad_version.into_entry().unwrap_err();
        assert!(
            error.contains("bad") && error.contains("version") && error.contains("semver"),
            "错误必须指出插件与字段：{error}"
        );

        let bad_provides = PlanEntrySpec {
            id: "bad-provides".into(),
            version: "1.0.0".into(),
            provides: BTreeMap::from([("svc".into(), "not-a-version".into())]),
            ..PlanEntrySpec::default()
        };
        let error = bad_provides.into_entry().unwrap_err();
        assert!(
            error.contains("bad-provides") && error.contains("provides.svc"),
            "错误必须指出插件与字段：{error}"
        );

        let bad_requires = PlanEntrySpec {
            id: "bad-requires".into(),
            version: "1.0.0".into(),
            requires: BTreeMap::from([("svc".into(), "not a range".into())]),
            ..PlanEntrySpec::default()
        };
        let error = bad_requires.into_entry().unwrap_err();
        assert!(
            error.contains("bad-requires") && error.contains("requires.svc"),
            "错误必须指出插件与字段：{error}"
        );

        let bad_optional = PlanEntrySpec {
            id: "bad-opt".into(),
            version: "1.0.0".into(),
            optional_requires: BTreeMap::from([("tools".into(), "not a range".into())]),
            ..PlanEntrySpec::default()
        };
        let error = bad_optional.into_entry().unwrap_err();
        assert!(
            error.contains("bad-opt") && error.contains("optionalRequires.tools"),
            "错误必须指出插件与字段：{error}"
        );
    }

    #[test]
    fn optional_requires_allows_missing_but_validates_present_provider() {
        // 无提供者 ⇒ 允许缺席，不报错
        let entries = vec![entry_with_optional(
            "engine",
            "1.0.0",
            &[],
            &[],
            &[("tools", "^1.0")],
        )];
        let plan = resolve(&entries).expect("可选依赖缺席时必须通过求解");
        assert!(!plan.providers.contains_key("tools"));

        // 有兼容提供者 ⇒ 选中并登记
        let entries = vec![
            entry("tools-impl", "1.2.0", &[("tools", "1.2.0")], &[]),
            entry_with_optional("engine", "1.0.0", &[], &[], &[("tools", "^1.0")]),
        ];
        let plan = resolve(&entries).expect("兼容的可选提供者必须通过求解");
        assert_eq!(plan.providers["tools"].plugin, "tools-impl");

        // 有不兼容提供者 ⇒ 必须报错
        let entries = vec![
            entry("tools-v2", "2.0.0", &[("tools", "2.0.0")], &[]),
            entry_with_optional("engine", "1.0.0", &[], &[], &[("tools", "^1.0")]),
        ];
        let errors = resolve(&entries).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|err| err.contains("可选需要") && err.contains("tools")),
            "存在不兼容提供者时必须拒绝：{errors:?}"
        );
    }

    #[test]
    fn rejects_ambiguous_lower_version_providers() {
        let entries = vec![
            entry("p-v2", "2.0.0", &[("svc", "2.0.0")], &[]),
            entry("p-v1-a", "1.0.0", &[("svc", "1.0.0")], &[]),
            entry("p-v1-b", "1.0.0", &[("svc", "1.0.0")], &[]),
            entry("consumer", "1.0.0", &[], &[("svc", "^1")]),
        ];
        let errors = resolve(&entries).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|err| err.contains("svc") && err.contains("1.0.0") && err.contains("p-v1-a")),
            "低版本并列提供者必须报歧义：{errors:?}"
        );
    }
}
