use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::manifest::{
    Capability, DEFAULT_MODES, Package, entry_is_function, entry_is_ui, looks_like_host_path,
    parse_bool,
};
use super::ModError;

const RUNTIME_KEYS: [&str; 6] = [
    "installed_mods",
    "loaded_mods",
    "mod_runtime",
    "mods_runtime",
    "active_mods",
    "mod_deployment",
];
const CLIENT_LOBBY_MAX_BYTES: usize = 1024 * 1024;
const HOST_PATH_KEYS: [&str; 12] = [
    "path",
    "file",
    "file_path",
    "source_path",
    "local_path",
    "original_path",
    "absolute_path",
    "workspace_path",
    "root_path",
    "root",
    "directory_path",
    "host_path",
];

#[derive(Clone, Debug)]
pub struct DeploymentPaths {
    pub server_key: String,
    pub directory: PathBuf,
    pub client_lobby: PathBuf,
    pub server_config: PathBuf,
    pub join_dependencies: PathBuf,
}

impl DeploymentPaths {
    pub fn relative_artifacts_json(&self) -> Value {
        let base = format!("deploy/servers/{}", self.server_key);
        json!({
            "client_content": format!("{base}/client-content"),
            "client_lobby": format!("{base}/client-content/res/astracraft/lobby.json"),
            "server_config": format!("{base}/server-config.json"),
            "join_dependencies": format!("{base}/join-dependencies.json")
        })
    }

    pub fn relative_paths_json(&self) -> Value {
        let base = format!("deploy/servers/{}", self.server_key);
        json!({
            "directory": base,
            "client_content": format!("{base}/client-content"),
            "client_lobby": format!("{base}/client-content/res/astracraft/lobby.json"),
            "server_config": format!("{base}/server-config.json"),
            "join_dependencies": format!("{base}/join-dependencies.json")
        })
    }
}

#[derive(Clone, Debug)]
pub struct Deployment {
    pub server: String,
    pub paths: DeploymentPaths,
    pub join_dependencies: Value,
    pub client_lobby: Value,
    pub server_config: Value,
    pub runtime: Value,
    pub homepage: Value,
    pub server_surface: Value,
    pub capabilities: Value,
}

pub fn safe_server_key(server: &str) -> String {
    let mut out = String::new();
    for byte in server.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_') {
            out.push(*byte as char);
        } else {
            out.push('_');
            out.push_str(&format!("{byte:02x}"));
        }
    }
    while out.starts_with('.') {
        out.replace_range(0..1, "_2e");
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

pub fn deployment_paths(root: &Path, server: &str) -> DeploymentPaths {
    let server_key = safe_server_key(server);
    let directory = root
        .join("deploy")
        .join("servers")
        .join(&server_key);
    DeploymentPaths {
        client_lobby: directory
            .join("client-content")
            .join("res")
            .join("astracraft")
            .join("lobby.json"),
        server_config: directory.join("server-config.json"),
        join_dependencies: directory.join("join-dependencies.json"),
        directory,
        server_key,
    }
}

pub fn build_deployment(
    root: &Path,
    server: &str,
    packages: &[&Package],
) -> Result<Deployment, ModError> {
    let mut sorted: Vec<&Package> = packages.to_vec();
    sorted.sort_by(|left, right| {
        left.manifest
            .mod_id
            .cmp(&right.manifest.mod_id)
            .then_with(|| left.manifest.version.cmp(&right.manifest.version))
    });
    let packages = &sorted;
    let paths = deployment_paths(root, server);
    let runtime = build_runtime(server, packages);
    let maps = build_maps(packages)?;
    let (portals, modes) = collect_portals(packages)?;
    let settings = collect_client_settings(packages)?;
    let (mod_declarations, required_capabilities) =
        build_client_mod_declarations(packages)?;
    let (client_capabilities, server_capabilities) = capability_views(packages);
    let paired = paired_capabilities(&client_capabilities, &server_capabilities);
    let required_on_join = required_on_join_packages(packages);
    let summaries = package_summaries(packages);
    let dependencies = dependency_edges(packages);
    let direct_room = direct_room_report(packages);

    let client_runtime = runtime.get("client").cloned().unwrap_or(Value::Null);
    let client_ui = client_runtime.get("ui").cloned().unwrap_or(Value::Null);
    let client_map = json!({
        "modes": modes,
        "entities": portals
    });

    let mut lobby = Map::new();
    // Match the deterministic package order used for lobby controls.
    let mut lighting = Map::new();
    for package in client_packages(packages) {
        if let Some(settings) = package.doc.as_ref().and_then(|doc| doc["lighting"].as_object()) {
            lighting.extend(settings.clone());
        }
    }
    if !lighting.is_empty() {
        lobby.insert("lighting".into(), Value::Object(lighting));
    }
    lobby.insert("format".into(), json!(1));
    lobby.insert("server".into(), Value::String(server.to_owned()));
    lobby.insert(
        "startup_mode".into(),
        Value::String(settings.startup_mode.clone()),
    );
    lobby.insert("controls".into(), Value::Object(settings.controls.clone()));
    if let Some(room_directory) = &settings.room_directory {
        lobby.insert("room_directory".into(), room_directory.clone());
    }
    lobby.insert("map".into(), client_map.clone());
    lobby.insert("mods".into(), Value::Array(mod_declarations.clone()));
    lobby.insert(
        "required_capabilities".into(),
        Value::Object(required_capabilities.clone()),
    );
    lobby.insert("runtime".into(), client_runtime.clone());
    lobby.insert("ui".into(), client_ui.clone());
    let mut lobby = Value::Object(lobby);

    let artifacts = paths.relative_artifacts_json();
    let capabilities_report = json!({
        "client": client_capabilities,
        "server": server_capabilities,
        "paired": paired,
        "required_on_join": required_on_join,
        "client_required": Value::Object(required_capabilities.clone())
    });

    let mut server_config = server_config_base();
    if let Some(party) = server_config
        .get_mut("party_config")
        .and_then(Value::as_object_mut)
    {
        party.insert("local_lobby_map".into(), client_map.clone());
        party.insert("local_mod_runtime".into(), runtime.clone());
    }
    server_config["workbench_mods"] = json!({
        "format": 1,
        "kind": "astracraft.workbench.server-mod-runtime",
        "server": server,
        "artifacts": artifacts.clone(),
        "modes": modes,
        "portals": portals,
        "runtime": runtime,
        "maps": maps,
        "capabilities": capabilities_report.clone(),
        "direct_room": direct_room.clone()
    });

    let mut join_dependencies = json!({
        "format": 1,
        "kind": "astracraft.workbench.join-dependencies",
        "server": server,
        "source": "server",
        "ready": true,
        "ok": true,
        "missing": [],
        "conflicts": [],
        "direct": false,
        "packages": summaries,
        "dependencies": dependencies,
        "required_capabilities": Value::Object(required_capabilities),
        "required_on_join": required_on_join,
        "capabilities": capabilities_report.clone(),
        "portals": portals,
        "modes": modes,
        "runtime": runtime,
        "direct_room": direct_room,
        "artifacts": artifacts
    });

    sanitize_public_value(&mut lobby);
    sanitize_public_value(&mut server_config);
    sanitize_public_value(&mut join_dependencies);
    ensure_no_host_paths(&lobby, "client-content lobby")?;
    ensure_no_host_paths(&server_config, "server-config")?;
    ensure_no_host_paths(&join_dependencies, "join-dependencies")?;
    let lobby_bytes = serde_json::to_vec_pretty(&lobby).map_err(|error| {
        ModError::internal(&format!("无法编码客户端大厅配置：{error}"))
    })?;
    if lobby_bytes.len() > CLIENT_LOBBY_MAX_BYTES {
        return Err(ModError::bad(
            "mod_package_invalid",
            &format!(
                "客户端大厅配置为 {} 字节，超过 1 MiB 限制",
                lobby_bytes.len()
            ),
        ));
    }

    let homepage = homepage_summary(&lobby, packages);
    let runtime_for_surface = join_dependencies
        .get("runtime")
        .cloned()
        .unwrap_or(Value::Null);
    let server_surface = server_surface(&runtime_for_surface, packages);
    let capabilities = join_dependencies
        .get("capabilities")
        .cloned()
        .unwrap_or(capabilities_report);
    Ok(Deployment {
        server: server.to_owned(),
        paths,
        join_dependencies,
        client_lobby: lobby,
        server_config,
        runtime: server_surface["runtime"].clone(),
        homepage,
        server_surface,
        capabilities,
    })
}

pub fn empty_join_dependencies(server: &str, root: &Path, missing: Vec<String>, conflicts: Vec<String>) -> Value {
    let paths = deployment_paths(root, server);
    let runtime = build_runtime(server, &[]);
    json!({
        "format": 1,
        "kind": "astracraft.workbench.join-dependencies",
        "server": server,
        "source": "server",
        "ready": false,
        "ok": false,
        "missing": missing,
        "conflicts": conflicts,
        "direct": false,
        "packages": [],
        "dependencies": [],
        "required_capabilities": {},
        "required_on_join": [],
        "capabilities": {"client": [], "server": [], "paired": [], "required_on_join": [], "client_required": {}},
        "portals": [],
        "modes": [],
        "runtime": runtime,
        "direct_room": direct_room_report(&[]),
        "artifacts": paths.relative_artifacts_json()
    })
}

fn build_runtime(server: &str, packages: &[&Package]) -> Value {
    let client = side_runtime(packages, "client");
    let server_side = side_runtime(packages, "server");
    let loaded: Vec<Value> = packages.iter().map(|package| package.summary()).collect();
    json!({
        "server": server,
        "direct": false,
        "client": client,
        "server_side": server_side,
        "ui": {
            "client": client.get("ui").cloned().unwrap_or(Value::Null),
            "server": server_side.get("ui").cloned().unwrap_or(Value::Null)
        },
        "functions": {
            "client": client.get("functions").cloned().unwrap_or(Value::Null),
            "server": server_side.get("functions").cloned().unwrap_or(Value::Null)
        },
        "mods": loaded
    })
}

fn side_runtime(packages: &[&Package], side: &str) -> Value {
    let mut mods = Vec::new();
    let mut entries = Vec::new();
    let mut ui_entries = Vec::new();
    let mut function_entries = Vec::new();
    let mut capabilities = Vec::new();
    for package in packages {
        let allowed = match side {
            "client" => matches!(package.manifest.side.as_str(), "client" | "both"),
            "server" => matches!(package.manifest.side.as_str(), "server" | "both"),
            _ => false,
        };
        if !allowed {
            continue;
        }
        mods.push(json!({
            "mod_id": package.manifest.mod_id,
            "version": package.manifest.version_text,
            "source": "server",
            "required_on_join": package.manifest.required_on_join
        }));
        for entry in &package.manifest.entries {
            let mut enriched = entry.as_object().cloned().unwrap_or_default();
            enriched.insert(
                "mod_id".into(),
                Value::String(package.manifest.mod_id.clone()),
            );
            enriched.insert(
                "version".into(),
                Value::String(package.manifest.version_text.clone()),
            );
            let value = Value::Object(enriched);
            entries.push(value.clone());
            if entry_is_ui(&value) {
                ui_entries.push(value.clone());
            } else if entry_is_function(&value) {
                function_entries.push(value);
            }
        }
        for capability in &package.manifest.capabilities {
            let mut cap = capability
                .raw
                .as_object()
                .cloned()
                .unwrap_or_default();
            cap.insert(
                "mod_id".into(),
                Value::String(package.manifest.mod_id.clone()),
            );
            cap.insert("protocol_version".into(), json!(capability.protocol_version));
            capabilities.push(Value::Object(cap));
        }
    }
    json!({
        "enabled": !mods.is_empty(),
        "mods": mods,
        "entries": entries,
        "ui": {
            "enabled": !ui_entries.is_empty(),
            "entries": ui_entries
        },
        "functions": {
            "enabled": !function_entries.is_empty(),
            "entries": function_entries
        },
        "capabilities": capabilities
    })
}

fn build_maps(packages: &[&Package]) -> Result<Vec<Value>, ModError> {
    let mut maps = Vec::new();
    for package in packages {
        let Some(doc) = &package.doc else {
            continue;
        };
        let clean = runtime_doc(doc);
        maps.push(json!({
            "mod_id": package.manifest.mod_id,
            "version": package.manifest.version_text,
            "name": clean
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(package.manifest.name.as_str()),
            "side": package.manifest.side,
            "source": "server",
            "document": clean
        }));
    }
    Ok(maps)
}

fn runtime_doc(doc: &Value) -> Value {
    let mut clean = doc.clone();
    if let Some(object) = clean.as_object_mut() {
        for key in RUNTIME_KEYS {
            object.remove(key);
        }
        object.remove("source");
        object.remove("files");
        if let Some(assets) = object.get("assets") {
            object.insert("assets".into(), asset_references(assets));
        }
    }
    scrub_host_paths(&mut clean);
    clean
}

fn asset_references(assets: &Value) -> Value {
    let Some(items) = assets.as_array() else {
        return Value::Array(Vec::new());
    };
    let mut references = Vec::new();
    for item in items {
        match item {
            Value::Object(map) => {
                let mut reference = Map::new();
                for key in [
                    "id",
                    "name",
                    "kind",
                    "origin",
                    "asset_source",
                    "asset_type",
                ] {
                    if let Some(value) = map.get(key).and_then(Value::as_str) {
                        if !looks_like_host_path(value) {
                            reference.insert(key.to_owned(), Value::String(value.to_owned()));
                        }
                    }
                }
                if let Some(value) = map.get("builtin").and_then(Value::as_bool) {
                    reference.insert("builtin".into(), Value::Bool(value));
                }
                if let Some(value) = map.get("source").and_then(Value::as_str) {
                    if !looks_like_host_path(value) {
                        reference.insert("source".into(), Value::String(value.to_owned()));
                    }
                }
                if !reference.is_empty() {
                    references.push(Value::Object(reference));
                }
            }
            Value::String(id) if !id.trim().is_empty() && !looks_like_host_path(id) => {
                references.push(Value::String(id.trim().to_owned()));
            }
            _ => {}
        }
    }
    Value::Array(references)
}

fn scrub_host_paths(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let keys: Vec<String> = map
                .iter()
                .filter(|(key, value)| {
                    (HOST_PATH_KEYS.contains(&key.as_str()) || key.as_str() == "source")
                        && value
                            .as_str()
                            .is_some_and(looks_like_host_path)
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys {
                map.remove(&key);
            }
            for child in map.values_mut() {
                scrub_host_paths(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_host_paths(item);
            }
        }
        _ => {}
    }
}

fn client_packages<'a>(packages: &[&'a Package]) -> Vec<&'a Package> {
    let mut selected: Vec<&'a Package> = packages
        .iter()
        .copied()
        .filter(|package| matches!(package.manifest.side.as_str(), "client" | "both"))
        .collect();
    selected.sort_by(|left, right| {
        left.manifest
            .mod_id
            .cmp(&right.manifest.mod_id)
            .then_with(|| left.manifest.version.cmp(&right.manifest.version))
    });
    selected
}

struct CompiledRing {
    id: String,
    position: [f64; 3],
    radius: f64,
    enabled: bool,
    primary_mode: Option<u64>,
    rules: Vec<Value>,
}

struct RawPortal {
    mod_id: String,
    entity_id: String,
    value: Map<String, Value>,
}

fn collect_portals(packages: &[&Package]) -> Result<(Vec<Value>, Vec<u64>), ModError> {
    let mut modes = BTreeSet::new();
    let mut raw_portals = Vec::new();
    for package in client_packages(packages) {
        let Some(doc) = &package.doc else {
            continue;
        };
        let package_modes = doc_modes(doc);
        modes.extend(package_modes.iter().copied());
        let Some(entities) = doc.get("entities").and_then(Value::as_array) else {
            continue;
        };
        for entity in entities {
            if entity.get("kind").and_then(Value::as_str) != Some("ring") {
                continue;
            }
            let compiled = compile_ring(entity, &package_modes).map_err(|error| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("{} 的光圈无法部署：{error}", package.label()),
                )
            })?;
            let label = match entity.get("label") {
                None | Some(Value::Null) => compiled
                    .primary_mode
                    .map(|mode| format!("模式 {mode}"))
                    .unwrap_or_else(|| compiled.id.clone()),
                Some(Value::String(label)) if !label.trim().is_empty() => label.trim().to_owned(),
                Some(_) => {
                    return Err(ModError::bad(
                        "mod_package_invalid",
                        &format!("{} 的光圈 {:?} label 无效", package.label(), compiled.id),
                    ));
                }
            };
            let mut value = Map::new();
            value.insert("kind".into(), Value::String("ring".into()));
            value.insert("label".into(), Value::String(label));
            value.insert("position".into(), json!(compiled.position));
            value.insert("radius".into(), json!(compiled.radius));
            value.insert("enabled".into(), Value::Bool(compiled.enabled));
            if let Some(mode) = compiled.primary_mode {
                modes.insert(mode);
                value.insert("mode".into(), json!(mode));
            }
            value.insert("rules".into(), Value::Array(compiled.rules));
            value.insert(
                "mod_id".into(),
                Value::String(package.manifest.mod_id.clone()),
            );
            value.insert(
                "version".into(),
                Value::String(package.manifest.version_text.clone()),
            );
            value.insert("entity_id".into(), Value::String(compiled.id.clone()));
            raw_portals.push(RawPortal {
                mod_id: package.manifest.mod_id.clone(),
                entity_id: compiled.id,
                value,
            });
        }
    }
    let mut counts = HashMap::new();
    for portal in &raw_portals {
        *counts.entry(portal.entity_id.clone()).or_insert(0_usize) += 1;
    }
    let mut used = HashSet::new();
    let mut portals = Vec::with_capacity(raw_portals.len());
    for portal in raw_portals {
        let preferred = if counts.get(&portal.entity_id).copied().unwrap_or(0) == 1
            && !used.contains(&portal.entity_id)
        {
            portal.entity_id.clone()
        } else {
            format!("{}:{}", portal.mod_id, portal.entity_id)
        };
        let mut identifier = preferred.clone();
        let mut suffix = 2_u64;
        while used.contains(&identifier) {
            identifier = format!("{preferred}:{suffix}");
            suffix += 1;
        }
        used.insert(identifier.clone());
        let mut value = portal.value;
        value.insert("id".into(), Value::String(identifier));
        portals.push(Value::Object(value));
    }
    Ok((portals, modes.into_iter().collect()))
}

fn doc_modes(doc: &Value) -> BTreeSet<u64> {
    let mut modes = BTreeSet::new();
    match doc.get("modes") {
        None | Some(Value::Null) => {
            modes.extend(DEFAULT_MODES);
        }
        Some(Value::Array(values)) => {
            for value in values {
                if let Some(mode) = value.as_u64() {
                    modes.insert(mode);
                }
            }
        }
        _ => {
            modes.extend(DEFAULT_MODES);
        }
    }
    modes
}

fn compile_ring(entity: &Value, modes: &BTreeSet<u64>) -> Result<CompiledRing, String> {
    let map = entity
        .as_object()
        .ok_or_else(|| "ring must be an object".to_owned())?;
    let id = map
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "ring is missing id".to_owned())?
        .to_owned();
    let values = map
        .get("position")
        .and_then(Value::as_array)
        .filter(|values| values.len() == 3)
        .ok_or_else(|| "ring position must contain three numbers".to_owned())?;
    let mut position = [0.0_f64; 3];
    for (slot, value) in position.iter_mut().zip(values) {
        *slot = value
            .as_f64()
            .filter(|number| number.is_finite())
            .ok_or_else(|| "ring position must contain finite numbers".to_owned())?;
    }
    let radius = map
        .get("radius")
        .and_then(Value::as_f64)
        .filter(|radius| radius.is_finite() && *radius > 0.0)
        .ok_or_else(|| "ring radius must be a finite positive number".to_owned())?;
    let enabled = parse_bool(map.get("enabled"), "ring.enabled", true).map_err(|_| {
        "ring.enabled must be a boolean".to_owned()
    })?;
    let default_mode = match map.get("mode") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| "ring mode must be a non-negative integer".to_owned())?,
        ),
    };
    let (rules, first_match, available_matches) = if let Some(raw_rules) = map.get("rules") {
        let raw_rules = raw_rules
            .as_array()
            .filter(|rules| !rules.is_empty())
            .ok_or_else(|| "ring rules must be a non-empty array".to_owned())?;
        let mut compiled_rules = Vec::with_capacity(raw_rules.len());
        let mut first_match = None;
        let mut available_matches = 0_u64;
        for (index, rule) in raw_rules.iter().enumerate() {
            let rule_map = rule
                .as_object()
                .ok_or_else(|| format!("rule[{index}] must be an object"))?;
            if rule_map.get("event").and_then(Value::as_str) != Some("enter") {
                return Err(format!("rule[{index}] only supports event \"enter\""));
            }
            let rule_enabled = parse_bool(
                rule_map.get("enabled"),
                &format!("rule[{index}].enabled"),
                true,
            )
            .map_err(|_| format!("rule[{index}].enabled must be a boolean"))?;
            let conditions = match rule_map.get("conditions") {
                None => Vec::new(),
                Some(value) => {
                    let list = value
                        .as_array()
                        .ok_or_else(|| format!("rule[{index}].conditions must be an array"))?;
                    let mut compiled = Vec::with_capacity(list.len());
                    for (condition_index, condition) in list.iter().enumerate() {
                        compiled.push(compile_runtime_condition(
                            condition,
                            modes,
                            &format!("rule[{index}].conditions[{condition_index}]"),
                        )?);
                    }
                    compiled
                }
            };
            let conditions_available = conditions.iter().all(|item| item.1);
            let raw_actions = rule_map
                .get("actions")
                .and_then(Value::as_array)
                .filter(|actions| !actions.is_empty())
                .ok_or_else(|| format!("rule[{index}] requires at least one action"))?;
            let mut actions = Vec::with_capacity(raw_actions.len());
            let mut canonical_conditions = Vec::with_capacity(conditions.len());
            for (condition, _) in conditions {
                canonical_conditions.push(condition);
            }
            for (action_index, action) in raw_actions.iter().enumerate() {
                let action_map = action.as_object().ok_or_else(|| {
                    format!("rule[{index}].actions[{action_index}] must be an object")
                })?;
                match action_map.get("type").and_then(Value::as_str) {
                    Some("match") => {
                        let mode = match action_map.get("mode") {
                            Some(value) => value.as_u64().ok_or_else(|| {
                                format!(
                                    "rule[{index}].actions[{action_index}].mode must be a non-negative integer"
                                )
                            })?,
                            None => default_mode.ok_or_else(|| {
                                format!(
                                    "rule[{index}].actions[{action_index}] is missing match mode"
                                )
                            })?,
                        };
                        validate_runtime_match_mode(mode, modes).map_err(|error| {
                            format!("rule[{index}].actions[{action_index}]: {error}")
                        })?;
                        if first_match.is_none() {
                            first_match = Some(mode);
                        }
                        if rule_enabled && conditions_available {
                            available_matches = available_matches.saturating_add(1);
                        }
                        let mut canonical = action_map.clone();
                        canonical.insert("type".into(), Value::String("match".into()));
                        canonical.insert("mode".into(), json!(mode));
                        actions.push(Value::Object(canonical));
                    }
                    Some("message") => {
                        let text = action_map
                            .get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                format!(
                                    "rule[{index}].actions[{action_index}] message action requires text"
                                )
                            })?;
                        let mut canonical = action_map.clone();
                        canonical.insert("type".into(), Value::String("message".into()));
                        canonical.insert("text".into(), Value::String(text.to_owned()));
                        actions.push(Value::Object(canonical));
                    }
                    Some(kind) => {
                        return Err(format!(
                            "rule[{index}].actions[{action_index}]: unsupported action {kind:?}"
                        ));
                    }
                    None => {
                        return Err(format!(
                            "rule[{index}].actions[{action_index}] is missing action type"
                        ));
                    }
                }
            }
            let mut canonical_rule = rule_map.clone();
            canonical_rule.insert("event".into(), Value::String("enter".into()));
            canonical_rule.insert("enabled".into(), Value::Bool(rule_enabled));
            canonical_rule.insert("conditions".into(), Value::Array(canonical_conditions));
            canonical_rule.insert("actions".into(), Value::Array(actions));
            compiled_rules.push(Value::Object(canonical_rule));
        }
        (compiled_rules, first_match, available_matches)
    } else {
        let mode = default_mode.ok_or_else(|| "ring has no match mode".to_owned())?;
        validate_runtime_match_mode(mode, modes)?;
        let rule = json!({
            "event": "enter",
            "enabled": true,
            "conditions": [],
            "actions": [{"type": "match", "mode": mode}]
        });
        (vec![rule], Some(mode), 1)
    };
    if enabled && available_matches > 1 {
        return Err("one ring entry cannot start more than one match".into());
    }
    let primary_mode = first_match.or(default_mode);
    if let Some(mode) = primary_mode {
        validate_runtime_match_mode(mode, modes)?;
    } else {
        return Err("ring has no match mode".into());
    }
    Ok(CompiledRing {
        id,
        position,
        radius,
        enabled,
        primary_mode,
        rules,
    })
}

fn compile_runtime_condition(
    condition: &Value,
    modes: &BTreeSet<u64>,
    context: &str,
) -> Result<(Value, bool), String> {
    if let Some(value) = condition.as_bool() {
        return Ok((Value::Bool(value), value));
    }
    let map = condition
        .as_object()
        .ok_or_else(|| format!("{context} must be a boolean or object"))?;
    match map.get("type").and_then(Value::as_str) {
        Some("always") => Ok((condition.clone(), true)),
        Some("enabled") => {
            let value = map
                .get("value")
                .and_then(Value::as_bool)
                .ok_or_else(|| format!("{context}: enabled condition requires boolean value"))?;
            Ok((condition.clone(), value))
        }
        Some("mode_available") => {
            let mode = map
                .get("mode")
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("{context}: mode_available requires integer mode"))?;
            Ok((condition.clone(), modes.contains(&mode)))
        }
        Some(kind) => Err(format!("{context}: unsupported condition {kind:?}")),
        None => Err(format!("{context}: condition is missing type")),
    }
}

fn validate_runtime_match_mode(mode: u64, modes: &BTreeSet<u64>) -> Result<(), String> {
    if !modes.contains(&mode) {
        return Err(format!("match mode {mode} is not present in document.modes"));
    }
    if !(1..=65_535).contains(&mode) {
        return Err(format!("match mode {mode} must be within 1..=65535"));
    }
    Ok(())
}

struct ClientSettings {
    startup_mode: String,
    controls: Map<String, Value>,
    room_directory: Option<Value>,
}

fn collect_client_settings(packages: &[&Package]) -> Result<ClientSettings, ModError> {
    let mut startup_mode: Option<String> = None;
    let mut controls = Map::new();
    let mut room_directory: Option<Value> = None;
    for package in client_packages(packages) {
        let context = package.label();
        inspect_declarations(
            &package.manifest.raw,
            &context,
            4,
            &mut startup_mode,
            &mut controls,
            &mut room_directory,
        )?;
        if let Some(doc) = &package.doc {
            inspect_declarations(
                doc,
                &context,
                4,
                &mut startup_mode,
                &mut controls,
                &mut room_directory,
            )?;
        }
    }
    Ok(ClientSettings {
        startup_mode: startup_mode.unwrap_or_else(|| "both".to_owned()),
        controls,
        room_directory,
    })
}

fn inspect_declarations(
    value: &Value,
    context: &str,
    depth: usize,
    startup_mode: &mut Option<String>,
    controls: &mut Map<String, Value>,
    room_directory: &mut Option<Value>,
) -> Result<(), ModError> {
    if depth == 0 {
        return Ok(());
    }
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    if let Some(value) = object.get("startup_mode") {
        if !value.is_null() {
            let mode = value.as_str().ok_or_else(|| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("{context}: startup_mode 必须是 main、lobby 或 both"),
                )
            })?;
            if !matches!(mode, "main" | "lobby" | "both") {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("{context}: startup_mode {mode:?} 无效"),
                ));
            }
            merge_unique_string(startup_mode, mode, context, "startup_mode")?;
        }
    }
    if let Some(value) = object.get("controls") {
        if !value.is_null() {
            merge_controls(value, context, controls)?;
        }
    }
    if let Some(value) = object.get("room_directory") {
        if !value.is_null() {
            merge_room_directory(value, context, room_directory)?;
        }
    }
    for key in ["home", "lobby", "ui", "config", "settings", "manifest_extra"] {
        if let Some(child) = object.get(key) {
            inspect_declarations(
                child,
                context,
                depth - 1,
                startup_mode,
                controls,
                room_directory,
            )?;
        }
    }
    if let Some(entries) = object.get("entries").and_then(Value::as_array) {
        for entry in entries {
            inspect_declarations(
                entry,
                context,
                depth - 1,
                startup_mode,
                controls,
                room_directory,
            )?;
        }
    }
    Ok(())
}

fn merge_unique_string(
    slot: &mut Option<String>,
    value: &str,
    context: &str,
    field: &str,
) -> Result<(), ModError> {
    match slot {
        Some(existing) if existing != value => Err(ModError::bad(
            "mod_package_invalid",
            &format!("{context}: {field} {value:?} 与另一个客户端模组声明的 {existing:?} 冲突"),
        )),
        Some(_) => Ok(()),
        None => {
            *slot = Some(value.to_owned());
            Ok(())
        }
    }
}

fn merge_controls(
    value: &Value,
    context: &str,
    controls: &mut Map<String, Value>,
) -> Result<(), ModError> {
    let declared = value.as_object().ok_or_else(|| {
        ModError::bad("mod_package_invalid", &format!("{context}: controls 必须是对象"))
    })?;
    for (key, row) in declared {
        if key.trim().is_empty() {
            return Err(ModError::bad(
                "mod_package_invalid",
                &format!("{context}: control 键不能为空"),
            ));
        }
        let row_object = row.as_object().ok_or_else(|| {
            ModError::bad(
                "mod_package_invalid",
                &format!("{context}: control {key:?} 必须是对象"),
            )
        })?;
        if let Some(label) = row_object.get("label")
            && !label.is_string()
        {
            return Err(ModError::bad(
                "mod_package_invalid",
                &format!("{context}: control {key:?}.label 必须是字符串"),
            ));
        }
        for field in ["dx", "dy", "width", "height", "font"] {
            if let Some(number) = row_object.get(field)
                && !number.as_f64().is_some_and(f64::is_finite)
            {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("{context}: control {key:?}.{field} 必须是有限数字"),
                ));
            }
        }
        if let Some(existing) = controls.get(key) {
            if existing != row {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("{context}: control {key:?} 与另一个客户端模组冲突"),
                ));
            }
        } else {
            controls.insert(key.clone(), row.clone());
        }
    }
    Ok(())
}

fn merge_room_directory(
    value: &Value,
    context: &str,
    room_directory: &mut Option<Value>,
) -> Result<(), ModError> {
    let declared = value.as_object().ok_or_else(|| {
        ModError::bad(
            "mod_package_invalid",
            &format!("{context}: room_directory 必须是对象"),
        )
    })?;
    if declared.is_empty() {
        return Ok(());
    }
    let host = declared
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .ok_or_else(|| {
            ModError::bad(
                "mod_package_invalid",
                &format!("{context}: room_directory.host 必须是非空字符串"),
            )
        })?;
    if host.chars().any(char::is_control)
        || host.chars().any(char::is_whitespace)
    {
        return Err(ModError::bad(
            "mod_package_invalid",
            &format!("{context}: room_directory.host 无效"),
        ));
    }
    let port = declared
        .get("port")
        .and_then(Value::as_u64)
        .filter(|port| (1..=65_535).contains(port))
        .ok_or_else(|| {
            ModError::bad(
                "mod_package_invalid",
                &format!("{context}: room_directory.port 必须在 1..=65535"),
            )
        })?;
    let mut canonical = declared.clone();
    canonical.insert("host".into(), Value::String(host.to_owned()));
    canonical.insert("port".into(), json!(port));
    let canonical = Value::Object(canonical);
    if let Some(existing) = room_directory {
        if existing != &canonical {
            return Err(ModError::bad(
                "mod_package_invalid",
                &format!("{context}: room_directory 与另一个客户端模组冲突"),
            ));
        }
    } else {
        *room_directory = Some(canonical);
    }
    Ok(())
}

struct ModDeclaration {
    requires_server: bool,
    protocol_version: u64,
    providers: Vec<Value>,
    first_mod_id: String,
    first_version: String,
    first_name: String,
}

fn build_client_mod_declarations(
    packages: &[&Package],
) -> Result<(Vec<Value>, Map<String, Value>), ModError> {
    let mut declarations: BTreeMap<String, ModDeclaration> = BTreeMap::new();
    let mut required: BTreeMap<String, u64> = BTreeMap::new();
    for package in client_packages(packages) {
        let manifest = &package.manifest;
        for requirement in &manifest.capability_requirements {
            add_required_capability(
                &mut required,
                &requirement.id,
                requirement.protocol_version,
                manifest,
            )?;
        }
        let paired: Vec<&Capability> = manifest
            .capabilities
            .iter()
            .filter(|capability| manifest.requires_peer || capability.required_on_join)
            .collect();
        let needs_server = manifest.requires_peer
            || manifest.required_on_join
            || !manifest.capability_requirements.is_empty()
            || !paired.is_empty();
        if needs_server {
            if paired.is_empty() {
                add_mod_declaration(
                    &mut declarations,
                    &manifest.mod_id,
                    true,
                    manifest.protocol_version,
                    manifest,
                )?;
            } else {
                for capability in paired {
                    add_required_capability(
                        &mut required,
                        &capability.id,
                        capability.protocol_version,
                        manifest,
                    )?;
                    add_mod_declaration(
                        &mut declarations,
                        &capability.id,
                        true,
                        capability.protocol_version,
                        manifest,
                    )?;
                }
            }
        } else {
            add_mod_declaration(
                &mut declarations,
                &manifest.mod_id,
                false,
                manifest.protocol_version,
                manifest,
            )?;
        }
    }
    let mut mods = Vec::with_capacity(declarations.len());
    for (id, declaration) in declarations {
        mods.push(json!({
            "id": id,
            "requires_server": declaration.requires_server,
            "protocol_version": declaration.protocol_version,
            "mod_id": declaration.first_mod_id,
            "version": declaration.first_version,
            "name": declaration.first_name,
            "providers": declaration.providers
        }));
    }
    let mut required_capabilities = Map::new();
    for (id, protocol_version) in required {
        required_capabilities.insert(id, json!(protocol_version));
    }
    Ok((mods, required_capabilities))
}

fn add_required_capability(
    target: &mut BTreeMap<String, u64>,
    id: &str,
    protocol_version: u64,
    manifest: &super::manifest::Manifest,
) -> Result<(), ModError> {
    if let Some(existing) = target.get(id) {
        if *existing != protocol_version {
            return Err(ModError::bad(
                "mod_package_invalid",
                &format!(
                    "{} 同时要求能力 {id:?} 的协议 {existing} 和 {protocol_version}",
                    manifest.label()
                ),
            ));
        }
    } else {
        target.insert(id.to_owned(), protocol_version);
    }
    Ok(())
}

fn add_mod_declaration(
    target: &mut BTreeMap<String, ModDeclaration>,
    id: &str,
    requires_server: bool,
    protocol_version: u64,
    manifest: &super::manifest::Manifest,
) -> Result<(), ModError> {
    let provider = json!({
        "mod_id": manifest.mod_id,
        "version": manifest.version_text,
        "name": manifest.name
    });
    if let Some(existing) = target.get_mut(id) {
        if existing.protocol_version != protocol_version {
            return Err(ModError::bad(
                "mod_package_invalid",
                &format!(
                    "{} 与另一个客户端声明的 {id:?} 协议 {} 冲突",
                    manifest.label(),
                    existing.protocol_version
                ),
            ));
        }
        existing.requires_server |= requires_server;
        if !existing.providers.iter().any(|item| {
            item.get("mod_id") == provider.get("mod_id")
                && item.get("version") == provider.get("version")
        }) {
            existing.providers.push(provider);
        }
    } else {
        target.insert(
            id.to_owned(),
            ModDeclaration {
                requires_server,
                protocol_version,
                providers: vec![provider],
                first_mod_id: manifest.mod_id.clone(),
                first_version: manifest.version_text.clone(),
                first_name: manifest.name.clone(),
            },
        );
    }
    Ok(())
}

fn capability_views(packages: &[&Package]) -> (Vec<Value>, Vec<Value>) {
    let mut client = Vec::new();
    let mut server = Vec::new();
    for package in packages {
        for capability in &package.manifest.capabilities {
            let mut item = capability
                .raw
                .as_object()
                .cloned()
                .unwrap_or_default();
            item.insert("id".into(), Value::String(capability.id.clone()));
            item.insert(
                "protocol_version".into(),
                json!(capability.protocol_version),
            );
            item.insert(
                "required_on_join".into(),
                Value::Bool(capability.required_on_join),
            );
            item.insert(
                "mod_id".into(),
                Value::String(package.manifest.mod_id.clone()),
            );
            item.insert(
                "version".into(),
                Value::String(package.manifest.version_text.clone()),
            );
            let value = Value::Object(item);
            if matches!(package.manifest.side.as_str(), "client" | "both") {
                client.push(value.clone());
            }
            if matches!(package.manifest.side.as_str(), "server" | "both") {
                server.push(value);
            }
        }
    }
    (client, server)
}

fn paired_capabilities(client: &[Value], server: &[Value]) -> Vec<Value> {
    let mut pairs: BTreeMap<(String, u64), (BTreeSet<String>, BTreeSet<String>)> =
        BTreeMap::new();
    for item in client {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(protocol) = item.get("protocol_version").and_then(Value::as_u64) else {
            continue;
        };
        let Some(mod_id) = item.get("mod_id").and_then(Value::as_str) else {
            continue;
        };
        pairs
            .entry((id.to_owned(), protocol))
            .or_default()
            .0
            .insert(mod_id.to_owned());
    }
    for item in server {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(protocol) = item.get("protocol_version").and_then(Value::as_u64) else {
            continue;
        };
        let Some(mod_id) = item.get("mod_id").and_then(Value::as_str) else {
            continue;
        };
        pairs
            .entry((id.to_owned(), protocol))
            .or_default()
            .1
            .insert(mod_id.to_owned());
    }
    pairs
        .into_iter()
        .filter(|(_, (client_mods, server_mods))| {
            !client_mods.is_empty() && !server_mods.is_empty()
        })
        .map(|((id, protocol), (client_mods, server_mods))| {
            json!({
                "id": id,
                "protocol_version": protocol,
                "client": client_mods.into_iter().collect::<Vec<_>>(),
                "server": server_mods.into_iter().collect::<Vec<_>>()
            })
        })
        .collect()
}

fn required_on_join_packages(packages: &[&Package]) -> Vec<Value> {
    let mut required = Vec::new();
    for package in packages {
        let manifest = &package.manifest;
        if manifest.required_on_join {
            required.push(json!({
                "mod_id": manifest.mod_id,
                "version": manifest.version_text,
                "side": manifest.side,
                "source": "server"
            }));
        }
        for capability in &manifest.capabilities {
            if capability.required_on_join {
                required.push(json!({
                    "mod_id": manifest.mod_id,
                    "version": manifest.version_text,
                    "side": manifest.side,
                    "source": "server",
                    "capability": capability.id,
                    "protocol_version": capability.protocol_version
                }));
            }
        }
    }
    required
}

fn package_summaries(packages: &[&Package]) -> Vec<Value> {
    let mut summaries = Vec::with_capacity(packages.len());
    for package in packages {
        let mut summary = package
            .manifest
            .raw
            .as_object()
            .cloned()
            .unwrap_or_default();
        summary.insert("source".into(), Value::String("server".into()));
        summary.insert("installed".into(), Value::Bool(true));
        summary.remove("path");
        let mut value = Value::Object(summary);
        scrub_host_paths(&mut value);
        summaries.push(value);
    }
    summaries
}

fn dependency_edges(packages: &[&Package]) -> Vec<Value> {
    let resolved: BTreeMap<&str, &str> = packages
        .iter()
        .map(|package| {
            (
                package.manifest.mod_id.as_str(),
                package.manifest.version_text.as_str(),
            )
        })
        .collect();
    let mut edges = Vec::new();
    for package in packages {
        for dependency in &package.manifest.dependencies {
            let resolved_version = resolved.get(dependency.mod_id.as_str()).copied();
            edges.push(json!({
                "from": {
                    "mod_id": package.manifest.mod_id,
                    "version": package.manifest.version_text
                },
                "mod_id": dependency.mod_id,
                "version_req": dependency.req_text,
                "resolved": resolved_version.map(|version| json!({
                    "mod_id": dependency.mod_id,
                    "version": version
                }))
            }));
        }
    }
    edges
}

fn direct_room_report(packages: &[&Package]) -> Value {
    fn own_block_reasons(package: &Package) -> Vec<&'static str> {
        let manifest = &package.manifest;
        let mut reasons = Vec::new();
        if manifest.side != "client" {
            reasons.push("server_side");
        }
        if manifest.requires_peer {
            reasons.push("requires_peer");
        }
        if manifest.required_on_join {
            reasons.push("required_on_join");
        }
        if !manifest.capability_requirements.is_empty()
            || manifest
                .capabilities
                .iter()
                .any(|capability| capability.required_on_join)
        {
            reasons.push("paired_capability");
        }
        reasons
    }
    let mut pure: BTreeMap<&str, bool> = packages
        .iter()
        .map(|package| {
            (
                package.manifest.mod_id.as_str(),
                own_block_reasons(package).is_empty(),
            )
        })
        .collect();
    loop {
        let mut changed = false;
        for package in packages {
            if pure
                .get(package.manifest.mod_id.as_str())
                .copied()
                == Some(true)
            {
                let deps_pure = package.manifest.dependencies.iter().all(|dependency| {
                    pure.get(dependency.mod_id.as_str())
                        .copied()
                        .unwrap_or(false)
                });
                if !deps_pure {
                    pure.insert(package.manifest.mod_id.as_str(), false);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut allowed = Vec::new();
    let mut blocked = Vec::new();
    for package in packages {
        let reasons = own_block_reasons(package);
        if reasons.is_empty()
            && pure
                .get(package.manifest.mod_id.as_str())
                .copied()
                .unwrap_or(false)
        {
            allowed.push(json!({
                "mod_id": package.manifest.mod_id,
                "version": package.manifest.version_text,
                "source": "server"
            }));
        } else {
            let mut reasons = reasons;
            if reasons.is_empty() {
                reasons.push("paired_dependency");
            }
            blocked.push(json!({
                "mod_id": package.manifest.mod_id,
                "version": package.manifest.version_text,
                "source": "server",
                "reasons": reasons
            }));
        }
    }
    json!({
        "uses_server_profile": false,
        "server_mods_ignored": true,
        "allowed_local_mods": allowed,
        "blocked_mods": blocked
    })
}

fn server_config_base() -> Value {
    json!({
        "format": 1,
        "kind": "astracraft.workbench.server-config",
        "scene_id": 357,
        "match_type": 0,
        "position": [260, 4, -791],
        "direction": 0.2,
        "rotation": [0, 0, 0, 1],
        "weather": "sunny",
        "start_game_hour": 12,
        "season_id": 0,
        "run_side": 0,
        "collision_id": 0,
        "enable_master": 1,
        "enable_team": 0,
        "party_config": {
            "end_settle_type": null,
            "teammate_info_solution": "color",
            "block_fight_data_name": null,
            "block_drop_only": null,
            "aoi": null,
            "spectate_skill_icon_solution": 0,
            "spectate_info_solution": 1,
            "revive_position_control": null,
            "spectate_begin_time": 0,
            "client_module": "lobby_scene",
            "show_hit_num": null,
            "skill_plan_mode": 1,
            "grade_report": null,
            "revive_shield_door_open_time": null,
            "if_safe": 0,
            "block_fight_data_by_garage": 1,
            "team_color_solution": 1,
            "enable_kill_self": null,
            "revive_shield_door_id": null,
            "tank_camera_arm_type": "info_camera_config",
            "is_die_join_observe": 1,
            "game_end_break_skill": null
        }
    })
}

fn homepage_summary(lobby: &Value, packages: &[&Package]) -> Value {
    let ui_entries: Vec<Value> = lobby
        .get("ui")
        .and_then(|ui| ui.get("entries"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let homepage_entries: Vec<Value> = ui_entries
        .into_iter()
        .filter(|entry| {
            matches!(
                super::manifest::entry_kind(entry).as_str(),
                "custom_home" | "home" | "homepage" | "main_menu" | "mainmenu" | "menu"
            )
        })
        .collect();
    let startup_mode = lobby
        .get("startup_mode")
        .and_then(Value::as_str)
        .unwrap_or("both");
    let required_packages: Vec<Value> = packages
        .iter()
        .filter(|package| {
            matches!(package.manifest.side.as_str(), "client" | "both")
                && package.manifest.required_on_join
        })
        .map(|package| {
            json!({
                "mod_id": package.manifest.mod_id,
                "version": package.manifest.version_text,
                "side": package.manifest.side
            })
        })
        .collect();
    json!({
        "configured": !homepage_entries.is_empty() || startup_mode != "both",
        "startup_mode": startup_mode,
        "entries": homepage_entries,
        "controls": lobby.get("controls").cloned().unwrap_or_else(|| json!({})),
        "room_directory": lobby.get("room_directory").cloned().unwrap_or(Value::Null),
        "required_on_join": required_packages,
        "required_capabilities": lobby.get("required_capabilities").cloned().unwrap_or_else(|| json!({})),
        "ready": lobby.get("mods").is_some()
    })
}

fn server_surface(runtime: &Value, packages: &[&Package]) -> Value {
    let server_side = runtime.get("server_side").cloned().unwrap_or(Value::Null);
    let ui = server_side.get("ui").cloned().unwrap_or(Value::Null);
    let functions = server_side.get("functions").cloned().unwrap_or(Value::Null);
    let capabilities = server_side
        .get("capabilities")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let provider_caps: Vec<(String, u64)> = packages
        .iter()
        .filter(|package| matches!(package.manifest.side.as_str(), "server" | "both"))
        .flat_map(|package| {
            package
                .manifest
                .capabilities
                .iter()
                .map(|capability| (capability.id.clone(), capability.protocol_version))
        })
        .collect();
    let services: Vec<Value> = functions
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|mut entry| {
            let capability = entry
                .get("capability")
                .or_else(|| entry.get("capability_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let protocol = entry.get("protocol_version").and_then(Value::as_u64);
            let effective = capability.as_ref().is_none_or(|id| {
                provider_caps.iter().any(|(provided, provided_protocol)| {
                    provided == id && protocol.is_none_or(|value| *provided_protocol == value)
                })
            });
            if let Some(object) = entry.as_object_mut() {
                object.insert("effective".into(), Value::Bool(effective));
                object.insert("declarative".into(), Value::Bool(true));
            }
            entry
        })
        .collect();
    let operations: Vec<Value> = services
        .iter()
        .filter(|entry| entry.get("effective").and_then(Value::as_bool) == Some(true))
        .cloned()
        .collect();
    json!({
        "enabled": server_side.get("enabled").cloned().unwrap_or(Value::Bool(false)),
        "runtime": server_side,
        "ui": ui,
        "functions": functions,
        "services": services,
        "operations": operations,
        "capabilities": capabilities,
        "executes_uploaded_code": false
    })
}

fn ensure_no_host_paths(value: &Value, artifact: &str) -> Result<(), ModError> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if let Some(text) = child.as_str() {
                    if private_path_text(key, text)
                    {
                        return Err(ModError::internal(&format!(
                            "{artifact} 包含本机路径字段 {key:?}"
                        )));
                    }
                }
                ensure_no_host_paths(child, artifact)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                ensure_no_host_paths(item, artifact)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn private_path_text(key: &str, text: &str) -> bool {
    let key = key.to_ascii_lowercase();
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("file://") {
        return true;
    }
    if looks_like_host_path(text) {
        let allowed_route = matches!(
            key.as_str(),
            "href" | "route" | "link" | "icon" | "command" | "join_dependencies"
        )
            && text.starts_with('/')
            && !text.starts_with("//")
            && !text.contains('\\')
            && !text.contains("..");
        return !allowed_route;
    }
    false
}

fn sensitive_public_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "password",
        "password_hash",
        "passwd",
        "secret",
        "credential",
        "token",
        "cookie",
        "admin_token",
        "access_token",
        "session_token",
        "api_key",
        "private_key",
        "authorization",
    ]
    .iter()
    .any(|needle| {
        let needle = *needle;
        key == needle || key.ends_with(format!("_{needle}").as_str())
    })
}

pub fn sanitize_public_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let remove: Vec<String> = map
                .iter()
                .filter_map(|(key, child)| {
                    if sensitive_public_key(key) {
                        return Some(key.clone());
                    }
                    if let Some(text) = child.as_str() {
                        if private_path_text(key, text) {
                            return Some(key.clone());
                        }
                    }
                    None
                })
                .collect();
            for key in remove {
                map.remove(&key);
            }
            for child in map.values_mut() {
                sanitize_public_value(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize_public_value(item);
            }
        }
        _ => {}
    }
}

pub fn extract_deployment(
    server_config: &Value,
) -> Result<(String, Vec<Package>), ModError> {
    let object = server_config.as_object().ok_or_else(|| {
        ModError::bad(
            "mod_deployment_invalid",
            "交付 server-config.json 必须是 JSON 对象",
        )
    })?;
    let workbench = object
        .get("workbench_mods")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ModError::bad(
                "mod_deployment_invalid",
                "server-config.json 缺少 workbench_mods 配置",
            )
        })?;
    if let Some(kind) = workbench.get("kind").and_then(Value::as_str)
        && kind != "astracraft.workbench.server-mod-runtime"
    {
        return Err(ModError::bad(
            "mod_deployment_invalid",
            &format!("不支持的交付配置类型 {kind:?}"),
        ));
    }
    let server = workbench
        .get("server")
        .or_else(|| workbench.get("runtime").and_then(|runtime| runtime.get("server")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|server| {
            !server.is_empty()
                && server.len() <= 128
                && !server.chars().any(char::is_control)
        })
        .unwrap_or("local")
        .to_owned();
    let runtime = workbench
        .get("runtime")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ModError::bad(
                "mod_deployment_invalid",
                "交付配置缺少 workbench_mods.runtime",
            )
        })?;
    let mut maps: HashMap<(String, String), Value> = HashMap::new();
    if let Some(items) = workbench.get("maps").and_then(Value::as_array) {
        for item in items {
            let Some(map) = item.as_object() else {
                continue;
            };
            let Some(mod_id) = map.get("mod_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(version) = map.get("version").and_then(Value::as_str) else {
                continue;
            };
            let Some(document) = map.get("document") else {
                continue;
            };
            maps.insert(
                (mod_id.to_owned(), version.to_owned()),
                document.clone(),
            );
        }
    }
    let mods = runtime
        .get("mods")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| {
            ModError::bad(
                "mod_deployment_invalid",
                "交付配置的 runtime.mods 没有可安装的模组清单",
            )
        })?;
    let mut packages = Vec::with_capacity(mods.len());
    let mut seen = HashSet::new();
    for (index, item) in mods.iter().enumerate() {
        let map = item.as_object().ok_or_else(|| {
            ModError::bad(
                "mod_deployment_invalid",
                &format!("runtime.mods[{index}] 必须是对象"),
            )
        })?;
        let mut manifest_map = map.clone();
        manifest_map.remove("installed");
        manifest_map.remove("path");
        manifest_map.remove("loaded");
        let mod_id = manifest_map
            .get("mod_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ModError::bad(
                    "mod_deployment_invalid",
                    &format!("runtime.mods[{index}] 缺少 mod_id"),
                )
            })?
            .to_owned();
        let version = manifest_map
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ModError::bad(
                    "mod_deployment_invalid",
                    &format!("runtime.mods[{index}] 缺少 version"),
                )
            })?
            .to_owned();
        if !seen.insert((mod_id.clone(), version.clone())) {
            return Err(ModError::bad(
                "mod_deployment_invalid",
                &format!("交付配置重复列出 {mod_id}@{version}"),
            ));
        }
        let doc = maps.get(&(mod_id, version)).cloned();
        let package = super::manifest::parse_parts(&Value::Object(manifest_map), doc)?;
        packages.push(package);
    }
    packages.sort_by(|left, right| {
        left.manifest
            .mod_id
            .cmp(&right.manifest.mod_id)
            .then_with(|| left.manifest.version.cmp(&right.manifest.version))
    });
    Ok((server, packages))
}
