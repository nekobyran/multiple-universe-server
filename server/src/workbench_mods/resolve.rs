use std::collections::{BTreeMap, HashSet, VecDeque};

use serde_json::{Value, json};

use super::manifest::{
    Capability, Package, entry_is_function, entry_kind,
};
use super::version::Version;

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    packages: BTreeMap<String, BTreeMap<Version, Package>>,
}

impl Catalog {
    pub fn replace(&mut self, package: Package) {
        let mod_id = package.manifest.mod_id.clone();
        let version = package.manifest.version.clone();
        self.packages
            .entry(mod_id)
            .or_default()
            .insert(version, package);
    }

    pub fn get(&self, mod_id: &str, version: &Version) -> Option<&Package> {
        self.packages.get(mod_id)?.get(version)
    }

    pub fn versions(&self, mod_id: &str) -> Option<&BTreeMap<Version, Package>> {
        self.packages.get(mod_id)
    }

    pub fn all(&self) -> impl Iterator<Item = &Package> {
        self.packages
            .values()
            .flat_map(|versions| versions.values())
    }

    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct SelectionPlan {
    pub ok: bool,
    pub packages: Vec<Package>,
    pub missing: Vec<String>,
    pub conflicts: Vec<String>,
    pub missing_packages: Vec<Value>,
    pub conflict_details: Vec<Value>,
    pub warnings: Vec<Value>,
}

impl SelectionPlan {
    pub fn failure_message(&self) -> String {
        let mut parts = Vec::new();
        if !self.missing.is_empty() {
            parts.push(format!("缺少：{}", self.missing.join("；")));
        }
        if !self.conflicts.is_empty() {
            parts.push(format!("冲突：{}", self.conflicts.join("；")));
        }
        parts.join(" | ")
    }
}

struct Issues {
    missing: Vec<String>,
    conflicts: Vec<String>,
    missing_packages: Vec<Value>,
    conflict_details: Vec<Value>,
    warnings: Vec<Value>,
    missing_keys: HashSet<String>,
    conflict_keys: HashSet<String>,
    warning_keys: HashSet<String>,
}

impl Issues {
    fn new() -> Self {
        Self {
            missing: Vec::new(),
            conflicts: Vec::new(),
            missing_packages: Vec::new(),
            conflict_details: Vec::new(),
            warnings: Vec::new(),
            missing_keys: HashSet::new(),
            conflict_keys: HashSet::new(),
            warning_keys: HashSet::new(),
        }
    }

    fn missing(&mut self, message: String, detail: Value) {
        if self.missing_keys.insert(message.clone()) {
            self.missing.push(message);
            self.missing_packages.push(detail);
        }
    }

    fn conflict(&mut self, code: &str, message: String, detail: Value) {
        let key = format!("{code}|{message}");
        if self.conflict_keys.insert(key) {
            self.conflicts.push(format!("{code}: {message}"));
            let mut object = detail.as_object().cloned().unwrap_or_default();
            object.insert("code".into(), Value::String(code.to_owned()));
            object.insert("message".into(), Value::String(message));
            self.conflict_details.push(Value::Object(object));
        }
    }

    fn warning(&mut self, code: &str, message: String, detail: Value) {
        let key = format!("{code}|{message}");
        if self.warning_keys.insert(key) {
            let mut object = detail.as_object().cloned().unwrap_or_default();
            object.insert("code".into(), Value::String(code.to_owned()));
            object.insert("message".into(), Value::String(message));
            self.warnings.push(Value::Object(object));
        }
    }
}

pub fn resolve_selection(
    catalog: &Catalog,
    roots: &[(String, Version)],
    runtime_version: &Version,
) -> SelectionPlan {
    let mut issues = Issues::new();
    let mut root_by_id: BTreeMap<String, Version> = BTreeMap::new();
    for (mod_id, version) in roots {
        if let Some(existing) = root_by_id.get(mod_id) {
            if existing != version {
                issues.conflict(
                    "version_conflict",
                    format!(
                        "{mod_id} 同时选择了 {existing} 和 {version}"
                    ),
                    json!({
                        "mod_id": mod_id,
                        "versions": [existing.to_string(), version.to_string()]
                    }),
                );
            }
            continue;
        }
        root_by_id.insert(mod_id.clone(), version.clone());
    }

    let mut selected: BTreeMap<String, Package> = BTreeMap::new();
    let mut queue = VecDeque::new();
    for (mod_id, version) in root_by_id {
        if let Some(package) = catalog.get(&mod_id, &version) {
            selected.insert(mod_id.clone(), package.clone());
            queue.push_back(mod_id);
        } else {
            issues.conflict(
                "package_missing",
                format!("已选模组 {mod_id}@{version} 尚未安装"),
                json!({
                    "mod_id": mod_id,
                    "version": version.to_string(),
                    "reason": "package_missing"
                }),
            );
        }
    }

    while let Some(mod_id) = queue.pop_front() {
        let Some(current) = selected.get(&mod_id).cloned() else {
            continue;
        };
        for dependency in &current.manifest.dependencies {
            if let Some(chosen) = selected.get(&dependency.mod_id) {
                if !dependency.req.matches(&chosen.manifest.version) {
                    issues.conflict(
                        "version_mismatch",
                        format!(
                            "{} 需要 {} {}，但当前解析为 {}",
                            current.manifest.label(),
                            dependency.mod_id,
                            dependency.req_text,
                            chosen.manifest.version_text
                        ),
                        json!({
                            "required_by": current.manifest.mod_id,
                            "mod_id": dependency.mod_id,
                            "requirement": dependency.req_text,
                            "selected_version": chosen.manifest.version_text
                        }),
                    );
                }
                continue;
            }
            let chosen = catalog
                .versions(&dependency.mod_id)
                .and_then(|versions| {
                    versions
                        .iter()
                        .rev()
                        .find(|(version, _)| dependency.req.matches(version))
                        .map(|(_, package)| package.clone())
                });
            if let Some(package) = chosen {
                queue.push_back(package.manifest.mod_id.clone());
                selected.insert(package.manifest.mod_id.clone(), package);
            } else {
                let available = catalog
                    .versions(&dependency.mod_id)
                    .map(|versions| {
                        versions
                            .keys()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                issues.missing(
                    format!(
                        "依赖 {} {} 由 {} 需要",
                        dependency.mod_id,
                        dependency.req_text,
                        current.manifest.mod_id
                    ),
                    json!({
                        "mod_id": dependency.mod_id,
                        "version_req": dependency.req_text,
                        "required_by": current.manifest.mod_id,
                        "available_versions": available
                    }),
                );
            }
        }
    }

    for package in selected.values() {
        if !package.manifest.runtime_range.matches(runtime_version) {
            issues.conflict(
                "runtime_incompatible",
                format!(
                    "{} 需要运行环境 {}，当前为 {}",
                    package.manifest.label(),
                    package.manifest.runtime_range_text,
                    runtime_version
                ),
                json!({
                    "mod_id": package.manifest.mod_id,
                    "runtime_range": package.manifest.runtime_range_text,
                    "runtime_version": runtime_version.to_string()
                }),
            );
        }
    }

    let selected_vec: Vec<Package> = selected.values().cloned().collect();
    check_capabilities(catalog, &selected_vec, &mut issues);
    check_service_declarations(&selected_vec, &mut issues);
    record_warnings(&selected_vec, &mut issues);

    let ok = issues.missing.is_empty() && issues.conflicts.is_empty();
    SelectionPlan {
        ok,
        packages: selected_vec,
        missing: issues.missing,
        conflicts: issues.conflicts,
        missing_packages: issues.missing_packages,
        conflict_details: issues.conflict_details,
        warnings: issues.warnings,
    }
}

struct Provider<'a> {
    package: &'a Package,
    capability: &'a Capability,
}

fn check_capabilities(catalog: &Catalog, packages: &[Package], issues: &mut Issues) {
    let providers: Vec<Provider<'_>> = packages
        .iter()
        .flat_map(|package| {
            package
                .manifest
                .capabilities
                .iter()
                .map(move |capability| Provider {
                    package,
                    capability,
                })
        })
        .collect();

    for package in packages {
        let manifest = &package.manifest;
        for requirement in &manifest.capability_requirements {
            let target_side = requirement
                .side
                .clone()
                .or_else(|| opposite_side(&manifest.side).map(str::to_owned));
            let exact = providers.iter().any(|provider| {
                provider_allowed(provider, manifest)
                    && provider.capability.id == requirement.id
                    && provider.capability.protocol_version == requirement.protocol_version
                    && side_serves(&provider.package.manifest.side, target_side.as_deref())
            });
            if exact {
                continue;
            }
            let mismatch = providers.iter().find(|provider| {
                provider_allowed(provider, manifest)
                    && provider.capability.id == requirement.id
                    && provider.capability.protocol_version != requirement.protocol_version
                    && side_serves(&provider.package.manifest.side, target_side.as_deref())
            });
            if let Some(provider) = mismatch {
                issues.conflict(
                    "capability_protocol_mismatch",
                    format!(
                        "{} 需要能力 {} 协议 {}，但 {} 提供协议 {}",
                        manifest.label(),
                        requirement.id,
                        requirement.protocol_version,
                        provider.package.manifest.label(),
                        provider.capability.protocol_version
                    ),
                    json!({
                        "mod_id": manifest.mod_id,
                        "capability": requirement.id,
                        "required_protocol": requirement.protocol_version,
                        "provided_protocol": provider.capability.protocol_version,
                        "provider": provider.package.manifest.mod_id
                    }),
                );
                continue;
            }
            let available = catalog.all().find(|candidate| {
                candidate.manifest.mod_id != manifest.mod_id
                    && candidate.manifest.capabilities.iter().any(|capability| {
                        capability.id == requirement.id
                            && capability.protocol_version == requirement.protocol_version
                            && side_serves(&candidate.manifest.side, target_side.as_deref())
                    })
            });
            if let Some(candidate) = available {
                issues.missing(
                    format!(
                        "能力 {} 协议 {}（{}）由 {} 需要",
                        requirement.id,
                        requirement.protocol_version,
                        target_side.as_deref().unwrap_or("任一端"),
                        manifest.mod_id
                    ),
                    json!({
                        "capability": requirement.id,
                        "protocol_version": requirement.protocol_version,
                        "side": target_side,
                        "required_by": manifest.mod_id,
                        "mod_id": candidate.manifest.mod_id,
                        "version_req": format!("={}", candidate.manifest.version_text)
                    }),
                );
            } else {
                let code = capability_gap_code(target_side.as_deref());
                issues.conflict(
                    code,
                    format!(
                        "{} 需要能力 {} 协议 {}{}",
                        manifest.label(),
                        requirement.id,
                        requirement.protocol_version,
                        target_side
                            .as_deref()
                            .map(|side| format!("（{side} 端）"))
                            .unwrap_or_default()
                    ),
                    json!({
                        "mod_id": manifest.mod_id,
                        "capability": requirement.id,
                        "protocol_version": requirement.protocol_version,
                        "side": target_side
                    }),
                );
            }
        }

        let mut paired_capabilities: Vec<&Capability> = manifest
            .capabilities
            .iter()
            .filter(|capability| manifest.requires_peer || capability.required_on_join)
            .collect();
        if manifest.requires_peer && manifest.capabilities.is_empty() {
            check_generic_peer(catalog, package, packages, issues);
        }
        paired_capabilities.sort_by(|left, right| {
            left.id
                .cmp(&right.id)
                .then_with(|| left.protocol_version.cmp(&right.protocol_version))
        });
        paired_capabilities.dedup_by(|left, right| {
            left.id == right.id && left.protocol_version == right.protocol_version
        });
        for capability in paired_capabilities {
            let target_side = opposite_side(&manifest.side).map(str::to_owned);
            let exact = providers.iter().any(|provider| {
                provider_allowed(provider, manifest)
                    && provider.capability.id == capability.id
                    && provider.capability.protocol_version == capability.protocol_version
                    && side_serves(&provider.package.manifest.side, target_side.as_deref())
            });
            if exact {
                continue;
            }
            let mismatch = providers.iter().find(|provider| {
                provider_allowed(provider, manifest)
                    && provider.capability.id == capability.id
                    && provider.capability.protocol_version != capability.protocol_version
                    && side_serves(&provider.package.manifest.side, target_side.as_deref())
            });
            if let Some(provider) = mismatch {
                issues.conflict(
                    "capability_protocol_mismatch",
                    format!(
                        "{} 的配套能力 {} 协议 {} 与 {} 提供的协议 {} 不符",
                        manifest.label(),
                        capability.id,
                        capability.protocol_version,
                        provider.package.manifest.label(),
                        provider.capability.protocol_version
                    ),
                    json!({
                        "mod_id": manifest.mod_id,
                        "capability": capability.id,
                        "required_protocol": capability.protocol_version,
                        "provided_protocol": provider.capability.protocol_version,
                        "provider": provider.package.manifest.mod_id
                    }),
                );
                continue;
            }
            let available = catalog.all().find(|candidate| {
                candidate.manifest.mod_id != manifest.mod_id
                    && candidate.manifest.capabilities.iter().any(|candidate_cap| {
                        candidate_cap.id == capability.id
                            && candidate_cap.protocol_version == capability.protocol_version
                            && side_serves(&candidate.manifest.side, target_side.as_deref())
                    })
            });
            if let Some(candidate) = available {
                issues.missing(
                    format!(
                        "{} 需要 {} 端配套包提供能力 {} 协议 {}",
                        manifest.mod_id,
                        target_side.as_deref().unwrap_or("另一端"),
                        capability.id,
                        capability.protocol_version
                    ),
                    json!({
                        "capability": capability.id,
                        "protocol_version": capability.protocol_version,
                        "side": target_side,
                        "required_by": manifest.mod_id,
                        "mod_id": candidate.manifest.mod_id,
                        "version_req": format!("={}", candidate.manifest.version_text)
                    }),
                );
            } else {
                let code = capability_gap_code(target_side.as_deref());
                issues.conflict(
                    code,
                    format!(
                        "{} 需要 {} 端配套能力 {} 协议 {}",
                        manifest.label(),
                        target_side.as_deref().unwrap_or("兼容端"),
                        capability.id,
                        capability.protocol_version
                    ),
                    json!({
                        "mod_id": manifest.mod_id,
                        "capability": capability.id,
                        "protocol_version": capability.protocol_version,
                        "side": target_side
                    }),
                );
            }
        }
    }
}

fn provider_allowed(provider: &Provider<'_>, manifest: &super::manifest::Manifest) -> bool {
    provider.package.manifest.mod_id != manifest.mod_id || manifest.side == "both"
}

fn check_generic_peer(
    catalog: &Catalog,
    package: &Package,
    packages: &[Package],
    issues: &mut Issues,
) {
    let manifest = &package.manifest;
    let target_side = opposite_side(&manifest.side);
    let related = |other: &super::manifest::Manifest| {
        if other.mod_id == manifest.mod_id {
            return false;
        }
        if !side_serves(&other.side, target_side) {
            return false;
        }
        let forward = manifest
            .dependencies
            .iter()
            .any(|dependency| dependency.mod_id == other.mod_id);
        let reverse = other
            .dependencies
            .iter()
            .any(|dependency| dependency.mod_id == manifest.mod_id);
        forward || reverse || other.requires_peer
    };
    if packages
        .iter()
        .any(|other| related(&other.manifest))
    {
        return;
    }
    if let Some(candidate) = catalog
        .all()
        .find(|candidate| related(&candidate.manifest))
    {
        issues.missing(
            format!(
                "{} 需要配套的 {} 端包 {}",
                manifest.label(),
                target_side.unwrap_or("另一端"),
                candidate.manifest.mod_id
            ),
            json!({
                "mod_id": candidate.manifest.mod_id,
                "version_req": "*",
                "side": target_side,
                "required_by": manifest.mod_id
            }),
        );
    } else {
        let code = capability_gap_code(target_side);
        issues.conflict(
            code,
            format!(
                "{} 需要配套的 {} 端包，但当前没有选择",
                manifest.label(),
                target_side.unwrap_or("另一端")
            ),
            json!({
                "mod_id": manifest.mod_id,
                "side": target_side,
                "reason": "requires_peer"
            }),
        );
    }
}

fn check_service_declarations(packages: &[Package], issues: &mut Issues) {
    let providers: Vec<&Capability> = packages
        .iter()
        .filter(|package| matches!(package.manifest.side.as_str(), "server" | "both"))
        .flat_map(|package| package.manifest.capabilities.iter())
        .collect();
    for package in packages {
        if !matches!(package.manifest.side.as_str(), "server" | "both") {
            continue;
        }
        for entry in &package.manifest.entries {
            if !entry_is_function(entry) {
                continue;
            }
            let Some(capability) = entry
                .get("capability")
                .or_else(|| entry.get("capability_id"))
                .or_else(|| entry.get("requires_capability"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            let protocol = entry.get("protocol_version").and_then(Value::as_u64);
            let matched = providers.iter().any(|provider| {
                provider.id == capability
                    && protocol.is_none_or(|value| provider.protocol_version == value)
            });
            if !matched {
                let entry_id = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("<unnamed>");
                issues.conflict(
                    "service_capability_missing",
                    format!(
                        "{} 的服务入口 {entry_id:?} 声明能力 {capability:?}，但没有已启用的服务端能力提供者",
                        package.manifest.label()
                    ),
                    json!({
                        "mod_id": package.manifest.mod_id,
                        "entry_id": entry_id,
                        "capability": capability,
                        "protocol_version": protocol
                    }),
                );
            }
        }
    }
}

fn record_warnings(packages: &[Package], issues: &mut Issues) {
    for package in packages {
        let manifest = &package.manifest;
        if !matches!(manifest.side.as_str(), "client" | "both") {
            continue;
        }
        let custom_home = manifest.entries.iter().any(|entry| {
            matches!(
                entry_kind(entry).as_str(),
                "custom_home" | "home" | "homepage" | "main_menu" | "mainmenu"
            )
        });
        if custom_home && !manifest.required_on_join {
            issues.warning(
                "custom_home_not_required_on_join",
                format!(
                    "{} 提供自定义主页，但未标记 required_on_join；未安装该包的玩家可能看不到入口",
                    manifest.label()
                ),
                json!({
                    "mod_id": manifest.mod_id,
                    "version": manifest.version_text
                }),
            );
        }
    }
}

fn opposite_side(side: &str) -> Option<&'static str> {
    match side {
        "client" => Some("server"),
        "server" => Some("client"),
        _ => None,
    }
}

fn side_serves(provider_side: &str, required_side: Option<&str>) -> bool {
    match required_side {
        None => true,
        Some("client") => matches!(provider_side, "client" | "both"),
        Some("server") => matches!(provider_side, "server" | "both"),
        Some("both") => provider_side == "both",
        _ => false,
    }
}

fn capability_gap_code(side: Option<&str>) -> &'static str {
    match side {
        Some("server") => "server_capability_missing",
        Some("client") => "client_capability_missing",
        _ => "capability_missing",
    }
}

pub fn selected_refs(plan: &SelectionPlan) -> Vec<(String, String)> {
    let mut refs: Vec<(String, String)> = plan
        .packages
        .iter()
        .map(|package| {
            (
                package.manifest.mod_id.clone(),
                package.manifest.version_text.clone(),
            )
        })
        .collect();
    refs.sort();
    refs
}

