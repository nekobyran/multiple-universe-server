use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::deploy::{
    self, Deployment, deployment_paths, empty_join_dependencies, safe_server_key,
};
use super::manifest::{Package, parse_uploaded_package, validate_mod_id};
use super::resolve::{Catalog, SelectionPlan, resolve_selection, selected_refs};
use super::version::Version;
use super::ModError;

const STORE_DIR: &str = "workbench-mods";
const STATE_KIND: &str = "astracraft.server-workbench-mods-state";

static STORE_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModRef {
    pub mod_id: String,
    pub version: String,
}

#[derive(Clone, Debug)]
struct StoredState {
    server: String,
    enabled: Vec<ModRef>,
    selected: Vec<ModRef>,
    updated_at: i64,
}

impl Default for StoredState {
    fn default() -> Self {
        Self {
            server: "local".to_owned(),
            enabled: Vec::new(),
            selected: Vec::new(),
            updated_at: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn for_config(config_path: &Path) -> Self {
        let config_dir = config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        Self {
            root: config_dir.join(STORE_DIR),
        }
    }

    fn state_path(&self) -> PathBuf {
        self.root.join("state.json")
    }

    fn packages_dir(&self) -> PathBuf {
        self.root.join("packages")
    }
}

#[derive(Clone, Debug)]
struct Workspace {
    store: Store,
    state: StoredState,
    catalog: Catalog,
    issues: Vec<Value>,
}

struct Evaluated {
    plan: SelectionPlan,
    deployment: Option<Deployment>,
    deployment_error: Option<String>,
}

pub struct PublicSnapshot {
    pub join_dependencies: Value,
    pub server_config: Value,
    pub client_lobby: Value,
    pub server_runtime: Value,
}

/// Cached capability switch derived from the generated workbench deployment.
/// Callers can safely query it from event handlers and room ticks without
/// rescanning installed packages or rebuilding deployment artifacts.
#[derive(Clone, Debug)]
pub(crate) struct RotarySwitch {
    store: Store,
    cache: Arc<Mutex<Option<RotarySwitchCache>>>,
}

#[derive(Clone, Debug)]
struct RotarySwitchCache {
    state_modified: Option<SystemTime>,
    state_len: u64,
    enabled: bool,
}

impl RotarySwitch {
    pub(crate) fn for_config(config_path: &Path) -> Self {
        Self {
            store: Store::for_config(config_path),
            cache: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        let state_path = self.store.state_path();
        let metadata = match fs::metadata(&state_path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                eprintln!("workbench rotary switch state is not a file");
                return false;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(error) => {
                eprintln!("workbench rotary switch state unavailable: {error}");
                return false;
            }
        };
        let modified = metadata.modified().ok();
        let len = metadata.len();
        let mut cache = self.cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.as_ref()
            && cached.state_modified == modified
            && cached.state_len == len
        {
            return cached.enabled;
        }
        let enabled = generated_deployment_allows_rotary(&self.store);
        *cache = Some(RotarySwitchCache {
            state_modified: modified,
            state_len: len,
            enabled,
        });
        enabled
    }
}

fn lock_store() -> MutexGuard<'static, ()> {
    STORE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn runtime_version() -> Result<Version, ModError> {
    Version::parse(env!("CARGO_PKG_VERSION")).map_err(|error| {
        ModError::internal(&format!("服务器运行版本配置无效：{error}"))
    })
}

pub fn overview(store: &Store, can_manage: bool) -> Result<Value, ModError> {
    let _guard = lock_store();
    let workspace = load_workspace(store)?;
    let evaluated = evaluate(&workspace)?;
    Ok(render_overview(&workspace, &evaluated, can_manage))
}

pub fn public_snapshot(store: &Store) -> Result<PublicSnapshot, ModError> {
    let _guard = lock_store();
    let workspace = load_workspace(store)?;
    let evaluated = evaluate(&workspace)?;
    let server = workspace.state.server.clone();
    let fallback = deploy::build_deployment(&workspace.store.root, &server, &[])?;
    let (join_dependencies, client_lobby, server_config, server_surface, homepage, capabilities) =
        if let Some(deployment) = &evaluated.deployment {
            (
                deployment.join_dependencies.clone(),
                deployment.client_lobby.clone(),
                deployment.server_config.clone(),
                deployment.server_surface.clone(),
                deployment.homepage.clone(),
                deployment.capabilities.clone(),
            )
        } else {
            let mut conflicts = evaluated.plan.conflicts.clone();
            if let Some(error) = &evaluated.deployment_error {
                conflicts.push(error.clone());
            }
            (
                empty_join_dependencies(
                    &server,
                    &workspace.store.root,
                    evaluated.plan.missing.clone(),
                    conflicts,
                ),
                fallback.client_lobby.clone(),
                fallback.server_config.clone(),
                fallback.server_surface.clone(),
                fallback.homepage.clone(),
                fallback.capabilities.clone(),
            )
        };
    let ready = evaluated.plan.ok && evaluated.deployment.is_some();
    let server_runtime = json!({
        "format": 1,
        "kind": "astracraft.server-runtime",
        "server": server.clone(),
        "ready": ready,
        "runtime": if ready {
            server_surface.get("runtime").cloned().unwrap_or(Value::Null)
        } else {
            fallback.server_surface.get("runtime").cloned().unwrap_or(Value::Null)
        },
        "ui": server_surface.get("ui").cloned().unwrap_or(Value::Null),
        "functions": server_surface.get("functions").cloned().unwrap_or(Value::Null),
        "services": server_surface.get("services").cloned().unwrap_or_else(|| json!([])),
        "operations": server_surface.get("operations").cloned().unwrap_or_else(|| json!([])),
        "capabilities": capabilities,
        "custom_home": homepage,
        "custom_home_ready": ready,
        "executes_uploaded_code": false,
        "join_dependencies": "/api/mods/join-dependencies",
        "artifacts": deployment_paths(&workspace.store.root, &server).relative_artifacts_json()
    });
    let mut snapshot = PublicSnapshot {
        join_dependencies,
        server_config,
        client_lobby,
        server_runtime,
    };
    deploy::sanitize_public_value(&mut snapshot.join_dependencies);
    deploy::sanitize_public_value(&mut snapshot.server_config);
    deploy::sanitize_public_value(&mut snapshot.client_lobby);
    deploy::sanitize_public_value(&mut snapshot.server_runtime);
    Ok(snapshot)
}

fn generated_deployment_allows_rotary(store: &Store) -> bool {
    let state_bytes = match fs::read(store.state_path()) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("workbench rotary switch state unavailable: {error}");
            return false;
        }
    };
    let state: Value = match serde_json::from_slice(&state_bytes) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("workbench rotary switch state is not valid JSON: {error}");
            return false;
        }
    };
    let server = state
        .get("server")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|server| !server.is_empty())
        .unwrap_or("local");
    let config_path = deployment_paths(&store.root, server).server_config;
    let config_bytes = match fs::read(&config_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("workbench rotary deployment marker unavailable: {error}");
            return false;
        }
    };
    let config: Value = match serde_json::from_slice(&config_bytes) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("workbench rotary deployment marker is not valid JSON: {error}");
            return false;
        }
    };
    let Some(workbench) = config.get("workbench_mods").and_then(Value::as_object) else {
        eprintln!("workbench rotary deployment marker is missing workbench_mods");
        return false;
    };
    if let Some(kind) = workbench.get("kind").and_then(Value::as_str)
        && kind != "astracraft.workbench.server-mod-runtime"
    {
        eprintln!("workbench rotary deployment marker has an unsupported kind");
        return false;
    }
    workbench
        .get("capabilities")
        .and_then(|value| value.get("server"))
        .and_then(Value::as_array)
        .is_some_and(|capabilities| {
            capabilities.iter().any(|capability| {
                capability.get("id").and_then(Value::as_str)
                    == Some(crate::arena::rotary::ROTARY_CAPABILITY)
                    && capability.get("protocol_version").and_then(Value::as_u64)
                        == Some(u64::from(crate::arena::rotary::ROTARY_PROTOCOL))
            })
        })
}

pub fn install_packages(
    store: &Store,
    incoming: Vec<Package>,
    can_manage: bool,
) -> Result<Value, ModError> {
    if incoming.is_empty() {
        return Err(ModError::bad("mod_package_invalid", "没有可安装的模组包"));
    }
    let _guard = lock_store();
    let workspace = load_workspace(store)?;
    let mut next_catalog = workspace.catalog.clone();
    let mut seen = BTreeSet::new();
    for package in &incoming {
        let key = (
            package.manifest.mod_id.clone(),
            package.manifest.version_text.clone(),
        );
        if !seen.insert(key) {
            return Err(ModError::bad(
                "mod_package_invalid",
                &format!("上传内容重复包含 {}", package.label()),
            ));
        }
        next_catalog.replace(package.clone());
    }
    let current_plan = resolve_workspace(&workspace)?;
    let roots = parse_refs(&workspace.state.enabled)?;
    let next_plan = resolve_selection(&next_catalog, &roots, &runtime_version()?);
    let current_selected: BTreeSet<(String, String)> = current_plan
        .packages
        .iter()
        .map(|package| {
            (
                package.manifest.mod_id.clone(),
                package.manifest.version_text.clone(),
            )
        })
        .collect();
    let touches_selected = incoming.iter().any(|package| {
        current_selected.contains(&(
            package.manifest.mod_id.clone(),
            package.manifest.version_text.clone(),
        ))
    });
    let next_selected = selected_refs(&next_plan);
    let current_selected_refs: Vec<(String, String)> = workspace
        .state
        .selected
        .iter()
        .map(|item| (item.mod_id.clone(), item.version.clone()))
        .collect();
    let should_refresh = touches_selected
        || (!current_plan.ok && next_plan.ok)
        || (next_plan.ok && next_selected != current_selected_refs);

    let mut next_state = workspace.state.clone();
    if should_refresh {
        if !next_plan.ok {
            return Err(resolution_error(&next_plan));
        }
        let refs: Vec<&Package> = next_plan.packages.iter().collect();
        let deployment = deploy::build_deployment(&store.root, &next_state.server, &refs)?;
        next_state.selected = refs_from_pairs(&next_selected);
        next_state.updated_at = crate::admin::now_seconds();
        write_package_files(store, &incoming)?;
        write_deployment(&deployment)?;
        write_state(store, &next_state)?;
    } else {
        write_package_files(store, &incoming)?;
    }

    let mut next_workspace = workspace;
    next_workspace.catalog = next_catalog;
    if should_refresh {
        next_workspace.state = next_state;
    }
    let evaluated = evaluate(&next_workspace)?;
    Ok(render_overview(&next_workspace, &evaluated, can_manage))
}

pub fn import_deployment(
    store: &Store,
    server: &str,
    packages: Vec<Package>,
    can_manage: bool,
) -> Result<Value, ModError> {
    if packages.is_empty() {
        return Err(ModError::bad(
            "mod_deployment_invalid",
            "工作台交付配置没有可安装的模组",
        ));
    }
    let server = server.trim();
    if server.is_empty()
        || server.len() > 128
        || server.chars().any(char::is_control)
    {
        return Err(ModError::bad(
            "mod_deployment_invalid",
            "交付配置中的服务器标识无效",
        ));
    }
    let _guard = lock_store();
    let workspace = load_workspace(store)?;
    let mut next_catalog = workspace.catalog.clone();
    let mut roots = Vec::with_capacity(packages.len());
    let mut enabled = Vec::with_capacity(packages.len());
    for package in &packages {
        next_catalog.replace(package.clone());
        roots.push((
            package.manifest.mod_id.clone(),
            package.manifest.version.clone(),
        ));
        enabled.push(ModRef {
            mod_id: package.manifest.mod_id.clone(),
            version: package.manifest.version_text.clone(),
        });
    }
    let plan = resolve_selection(&next_catalog, &roots, &runtime_version()?);
    if !plan.ok {
        return Err(resolution_error(&plan));
    }
    let refs: Vec<&Package> = plan.packages.iter().collect();
    let deployment = deploy::build_deployment(&store.root, server, &refs)?;
    enabled.sort_by(|left, right| {
        left.mod_id
            .cmp(&right.mod_id)
            .then_with(|| left.version.cmp(&right.version))
    });
    let mut next_state = workspace.state.clone();
    next_state.server = server.to_owned();
    next_state.enabled = enabled;
    next_state.selected = refs_from_pairs(&selected_refs(&plan));
    next_state.updated_at = crate::admin::now_seconds();
    write_package_files(store, &packages)?;
    write_deployment(&deployment)?;
    write_state(store, &next_state)?;
    let mut next_workspace = workspace;
    next_workspace.state = next_state;
    next_workspace.catalog = next_catalog;
    let evaluated = evaluate(&next_workspace)?;
    Ok(render_overview(&next_workspace, &evaluated, can_manage))
}

pub fn put_selection(
    store: &Store,
    enabled: Vec<ModRef>,
    can_manage: bool,
) -> Result<Value, ModError> {
    let _guard = lock_store();
    let workspace = load_workspace(store)?;
    select_refs_locked(&workspace, enabled, can_manage)
}

pub fn enable_package(
    store: &Store,
    mod_id: String,
    version: String,
    can_manage: bool,
) -> Result<Value, ModError> {
    validate_mod_id(&mod_id, "mod_id")?;
    let parsed = Version::parse(&version).map_err(|error| {
        ModError::bad("mod_package_invalid", &format!("version 无效：{error}"))
    })?;
    let version = parsed.to_string();
    let _guard = lock_store();
    let workspace = load_workspace(store)?;
    if workspace.catalog.get(&mod_id, &parsed).is_none() {
        return Err(ModError::not_found(
            "mod_package_not_found",
            &format!("模组包 {mod_id}@{version} 尚未安装"),
        ));
    }
    let mut enabled = workspace.state.enabled.clone();
    if enabled
        .iter()
        .any(|item| item.mod_id == mod_id && item.version == version)
    {
        let evaluated = evaluate(&workspace)?;
        return Ok(render_overview(&workspace, &evaluated, can_manage));
    }
    if let Some(existing) = enabled.iter().find(|item| item.mod_id == mod_id) {
        return Err(ModError::conflict(
            "version_conflict",
            &format!(
                "{mod_id} 已启用版本 {}，请先停用后再启用 {version}",
                existing.version
            ),
        ));
    }
    enabled.push(ModRef { mod_id, version });
    select_refs_locked(&workspace, enabled, can_manage)
}

pub fn disable_package(
    store: &Store,
    mod_id: String,
    version: String,
    can_manage: bool,
) -> Result<Value, ModError> {
    validate_mod_id(&mod_id, "mod_id")?;
    let parsed = Version::parse(&version).map_err(|error| {
        ModError::bad("mod_package_invalid", &format!("version 无效：{error}"))
    })?;
    let version = parsed.to_string();
    let _guard = lock_store();
    let workspace = load_workspace(store)?;
    let mut enabled = workspace.state.enabled.clone();
    enabled.retain(|item| !(item.mod_id == mod_id && item.version == version));
    if enabled.len() == workspace.state.enabled.len() {
        let evaluated = evaluate(&workspace)?;
        return Ok(render_overview(&workspace, &evaluated, can_manage));
    }
    select_refs_locked(&workspace, enabled, can_manage)
}

pub fn delete_package(
    store: &Store,
    mod_id: String,
    version: String,
    can_manage: bool,
) -> Result<Value, ModError> {
    validate_mod_id(&mod_id, "mod_id")?;
    let parsed = Version::parse(&version).map_err(|error| {
        ModError::bad("mod_package_invalid", &format!("version 无效：{error}"))
    })?;
    let version_text = parsed.to_string();
    let _guard = lock_store();
    let workspace = load_workspace(store)?;
    let plan = resolve_workspace(&workspace)?;
    let selected = plan.packages.iter().any(|package| {
        package.manifest.mod_id == mod_id && package.manifest.version == parsed
    });
    let enabled = workspace
        .state
        .enabled
        .iter()
        .any(|item| item.mod_id == mod_id && item.version == version_text);
    if selected || enabled {
        return Err(ModError::conflict(
            "package_selected",
            "该模组当前已启用或被依赖解析选中，请先停用后再删除",
        ));
    }
    let path = package_file_path(store, &mod_id, &version_text);
    if !path.is_file() {
        return Err(ModError::not_found(
            "mod_package_not_found",
            &format!("模组包 {mod_id}@{version_text} 尚未安装"),
        ));
    }
    fs::remove_file(&path).map_err(|error| {
        ModError::internal(&format!("无法删除模组包文件：{error}"))
    })?;
    let refreshed = load_workspace(store)?;
    let evaluated = evaluate(&refreshed)?;
    Ok(render_overview(&refreshed, &evaluated, can_manage))
}

fn select_refs_locked(
    workspace: &Workspace,
    mut enabled: Vec<ModRef>,
    can_manage: bool,
) -> Result<Value, ModError> {
    enabled.sort_by(|left, right| {
        left.mod_id
            .cmp(&right.mod_id)
            .then_with(|| left.version.cmp(&right.version))
    });
    let mut deduped = Vec::new();
    for item in enabled {
        if !deduped.iter().any(|existing: &ModRef| {
            existing.mod_id == item.mod_id && existing.version == item.version
        }) {
            deduped.push(item);
        }
    }
    let roots = parse_refs(&deduped)?;
    let plan = resolve_selection(&workspace.catalog, &roots, &runtime_version()?);
    if !plan.ok {
        return Err(resolution_error(&plan));
    }
    let refs: Vec<&Package> = plan.packages.iter().collect();
    let deployment = deploy::build_deployment(
        &workspace.store.root,
        &workspace.state.server,
        &refs,
    )?;
    let mut next_state = workspace.state.clone();
    next_state.enabled = deduped;
    next_state.selected = refs_from_pairs(&selected_refs(&plan));
    next_state.updated_at = crate::admin::now_seconds();
    write_deployment(&deployment)?;
    write_state(&workspace.store, &next_state)?;
    let mut next_workspace = workspace.clone();
    next_workspace.state = next_state;
    let evaluated = evaluate(&next_workspace)?;
    Ok(render_overview(&next_workspace, &evaluated, can_manage))
}

fn resolution_error(plan: &SelectionPlan) -> ModError {
    let message = plan.failure_message();
    ModError::conflict_with_details(
        "mod_resolution_failed",
        if message.is_empty() {
            "模组依赖或能力核对未通过".to_owned()
        } else {
            message
        },
        json!({
            "missing": plan.missing.clone(),
            "conflicts": plan.conflicts.clone(),
            "missing_packages": plan.missing_packages.clone(),
            "conflict_details": plan.conflict_details.clone(),
            "warnings": plan.warnings.clone()
        }),
    )
}

fn load_workspace(store: &Store) -> Result<Workspace, ModError> {
    let state = read_state(store)?;
    let (catalog, issues) = load_catalog(store)?;
    Ok(Workspace {
        store: store.clone(),
        state,
        catalog,
        issues,
    })
}

fn read_state(store: &Store) -> Result<StoredState, ModError> {
    let path = store.state_path();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StoredState::default());
        }
        Err(error) => {
            return Err(ModError::internal(&format!(
                "无法读取模组状态文件：{error}"
            )));
        }
    };
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
        ModError::internal(&format!("模组状态文件不是有效 JSON：{error}"))
    })?;
    let object = value.as_object().ok_or_else(|| {
        ModError::internal("模组状态文件必须是对象")
    })?;
    if object
        .get("format")
        .and_then(Value::as_u64)
        .is_some_and(|format| format != 1)
    {
        return Err(ModError::internal("不支持的模组状态格式版本"));
    }
    if let Some(kind) = object.get("kind").and_then(Value::as_str)
        && kind != STATE_KIND
    {
        return Err(ModError::internal("模组状态文件类型不匹配"));
    }
    let mut state = StoredState::default();
    if let Some(server) = object.get("server").and_then(Value::as_str) {
        let server = server.trim();
        if !server.is_empty()
            && server.len() <= 128
            && !server.chars().any(char::is_control)
        {
            state.server = server.to_owned();
        }
    }
    if let Some(enabled) = object.get("enabled").and_then(Value::as_array) {
        state.enabled = enabled
            .iter()
            .filter_map(|item| serde_json::from_value::<ModRef>(item.clone()).ok())
            .collect();
    }
    if let Some(selected) = object.get("selected").and_then(Value::as_array) {
        state.selected = selected
            .iter()
            .filter_map(|item| serde_json::from_value::<ModRef>(item.clone()).ok())
            .collect();
    }
    state.updated_at = object
        .get("updated_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(state)
}

fn load_catalog(store: &Store) -> Result<(Catalog, Vec<Value>), ModError> {
    let mut catalog = Catalog::default();
    let mut issues = Vec::new();
    let packages_dir = store.packages_dir();
    let directories = match fs::read_dir(&packages_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((catalog, issues));
        }
        Err(error) => {
            return Err(ModError::internal(&format!(
                "无法读取模组包目录：{error}"
            )));
        }
    };
    for directory in directories {
        let directory = match directory {
            Ok(entry) => entry.path(),
            Err(error) => {
                issues.push(json!({"file": "packages", "message": error.to_string()}));
                continue;
            }
        };
        if !directory.is_dir() {
            continue;
        }
        let files = match fs::read_dir(&directory) {
            Ok(files) => files,
            Err(error) => {
                issues.push(json!({
                    "file": directory.file_name().and_then(|name| name.to_str()).unwrap_or("packages"),
                    "message": error.to_string()
                }));
                continue;
            }
        };
        for file in files {
            let path = match file {
                Ok(entry) => entry.path(),
                Err(error) => {
                    issues.push(json!({"file": "packages", "message": error.to_string()}));
                    continue;
                }
            };
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let display = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("package.json")
                .to_owned();
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    issues.push(json!({"file": display, "message": error.to_string()}));
                    continue;
                }
            };
            let value: Value = match serde_json::from_slice(&bytes) {
                Ok(value) => value,
                Err(error) => {
                    issues.push(json!({"file": display, "message": error.to_string()}));
                    continue;
                }
            };
            let package = match parse_uploaded_package(&value) {
                Ok(package) => package,
                Err(error) => {
                    issues.push(json!({"file": display, "message": error.message}));
                    continue;
                }
            };
            let key = (
                package.manifest.mod_id.clone(),
                package.manifest.version_text.clone(),
            );
            let already_present = catalog
                .get(&key.0, &package.manifest.version)
                .is_some();
            if already_present {
                issues.push(json!({
                    "file": display,
                    "message": format!("重复的模组版本 {}@{}", key.0, key.1)
                }));
                continue;
            }
            catalog.replace(package);
        }
    }
    Ok((catalog, issues))
}

fn evaluate(workspace: &Workspace) -> Result<Evaluated, ModError> {
    let plan = resolve_workspace(workspace)?;
    if !plan.ok {
        return Ok(Evaluated {
            plan,
            deployment: None,
            deployment_error: None,
        });
    }
    let refs: Vec<&Package> = plan.packages.iter().collect();
    match deploy::build_deployment(
        &workspace.store.root,
        &workspace.state.server,
        &refs,
    ) {
        Ok(deployment) => Ok(Evaluated {
            plan,
            deployment: Some(deployment),
            deployment_error: None,
        }),
        Err(error) => Ok(Evaluated {
            plan,
            deployment: None,
            deployment_error: Some(error.message),
        }),
    }
}

fn resolve_workspace(workspace: &Workspace) -> Result<SelectionPlan, ModError> {
    let roots = match parse_refs(&workspace.state.enabled) {
        Ok(roots) => roots,
        Err(error) => {
            let mut plan = resolve_selection(
                &workspace.catalog,
                &[],
                &runtime_version()?,
            );
            plan.ok = false;
            plan.conflicts.push(format!("state: {}", error.message));
            plan.conflict_details.push(json!({
                "code": "state_invalid",
                "message": error.message
            }));
            return Ok(plan);
        }
    };
    Ok(resolve_selection(
        &workspace.catalog,
        &roots,
        &runtime_version()?,
    ))
}

fn parse_refs(refs: &[ModRef]) -> Result<Vec<(String, Version)>, ModError> {
    let mut parsed = Vec::with_capacity(refs.len());
    for item in refs {
        validate_mod_id(&item.mod_id, "mod_id")?;
        let version = Version::parse(&item.version).map_err(|error| {
            ModError::bad(
                "mod_package_invalid",
                &format!("{} 的版本无效：{error}", item.mod_id),
            )
        })?;
        parsed.push((item.mod_id.clone(), version));
    }
    Ok(parsed)
}

fn refs_from_pairs(pairs: &[(String, String)]) -> Vec<ModRef> {
    pairs
        .iter()
        .map(|(mod_id, version)| ModRef {
            mod_id: mod_id.clone(),
            version: version.clone(),
        })
        .collect()
}

fn render_overview(workspace: &Workspace, evaluated: &Evaluated, can_manage: bool) -> Value {
    let server = workspace.state.server.clone();
    let paths = deployment_paths(&workspace.store.root, &server);
    let fallback = deploy::build_deployment(&workspace.store.root, &server, &[]).ok();
    let (join_dependencies, client_lobby, runtime, server_surface, homepage, capabilities) =
        if let Some(deployment) = &evaluated.deployment {
            (
                deployment.join_dependencies.clone(),
                deployment.client_lobby.clone(),
                deployment.runtime.clone(),
                deployment.server_surface.clone(),
                deployment.homepage.clone(),
                deployment.capabilities.clone(),
            )
        } else {
            let mut conflicts = evaluated.plan.conflicts.clone();
            if let Some(error) = &evaluated.deployment_error {
                conflicts.push(error.clone());
            }
            let empty_join = empty_join_dependencies(
                &server,
                &workspace.store.root,
                evaluated.plan.missing.clone(),
                conflicts,
            );
            let lobby = fallback
                .as_ref()
                .map(|deployment| deployment.client_lobby.clone())
                .unwrap_or(Value::Null);
            let surface = fallback
                .as_ref()
                .map(|deployment| deployment.server_surface.clone())
                .unwrap_or_else(|| {
                    json!({
                        "enabled": false,
                        "runtime": Value::Null,
                        "ui": {"enabled": false, "entries": []},
                        "functions": {"enabled": false, "entries": []},
                        "services": [],
                        "operations": [],
                        "capabilities": []
                    })
                });
            let home = fallback
                .as_ref()
                .map(|deployment| deployment.homepage.clone())
                .unwrap_or(Value::Null);
            let caps = fallback
                .as_ref()
                .map(|deployment| deployment.capabilities.clone())
                .unwrap_or_else(|| {
                    json!({
                        "client": [],
                        "server": [],
                        "paired": [],
                        "required_on_join": [],
                        "client_required": {}
                    })
                });
            (
                empty_join,
                lobby,
                surface.get("runtime").cloned().unwrap_or(Value::Null),
                surface,
                home,
                caps,
            )
        };
    let ok = evaluated.plan.ok && evaluated.deployment.is_some();
    let enabled_set: BTreeSet<(String, String)> = workspace
        .state
        .enabled
        .iter()
        .map(|item| (item.mod_id.clone(), item.version.clone()))
        .collect();
    let selected_set: BTreeSet<(String, String)> = evaluated
        .plan
        .packages
        .iter()
        .map(|package| {
            (
                package.manifest.mod_id.clone(),
                package.manifest.version_text.clone(),
            )
        })
        .collect();
    let mut installed = Vec::new();
    let mut catalog_packages: Vec<&Package> = workspace.catalog.all().collect();
    catalog_packages.sort_by(|left, right| {
        left.manifest
            .mod_id
            .cmp(&right.manifest.mod_id)
            .then_with(|| left.manifest.version.cmp(&right.manifest.version))
    });
    for package in catalog_packages {
        let key = (
            package.manifest.mod_id.clone(),
            package.manifest.version_text.clone(),
        );
        let mut summary = package.summary();
        if let Some(object) = summary.as_object_mut() {
            let is_enabled = enabled_set.contains(&key);
            let is_selected = selected_set.contains(&key);
            object.insert("enabled".into(), Value::Bool(is_enabled));
            object.insert("selected".into(), Value::Bool(is_selected));
            object.insert(
                "dependency_only".into(),
                Value::Bool(is_selected && !is_enabled),
            );
        }
        installed.push(summary);
    }
    let conflicts = if let Some(error) = &evaluated.deployment_error {
        let mut values = evaluated.plan.conflicts.clone();
        values.push(error.clone());
        values
    } else {
        evaluated.plan.conflicts.clone()
    };
    let installed_count = installed.len();
    json!({
        "ok": ok,
        "kind": "astracraft.server-workbench-mods",
        "format": 1,
        "server": server,
        "runtime_version": env!("CARGO_PKG_VERSION"),
        "can_manage": can_manage,
        "executes_uploaded_code": false,
        "installed": installed,
        "installed_count": installed_count,
        "enabled": workspace.state.enabled.clone(),
        "selected": selected_refs(&evaluated.plan),
        "missing": evaluated.plan.missing.clone(),
        "conflicts": conflicts,
        "missing_packages": evaluated.plan.missing_packages.clone(),
        "conflict_details": evaluated.plan.conflict_details.clone(),
        "warnings": evaluated.plan.warnings.clone(),
        "storage_issues": workspace.issues.clone(),
        "runtime": runtime,
        "ui": server_surface.get("ui").cloned().unwrap_or(Value::Null),
        "server_ui": server_surface.get("ui").cloned().unwrap_or(Value::Null),
        "functions": server_surface.get("functions").cloned().unwrap_or(Value::Null),
        "services": server_surface.get("services").cloned().unwrap_or_else(|| json!([])),
        "operations": server_surface.get("operations").cloned().unwrap_or_else(|| json!([])),
        "capabilities": capabilities,
        "custom_home": homepage,
        "join_dependencies": join_dependencies,
        "client_lobby": client_lobby,
        "artifacts": paths.relative_paths_json(),
        "deployment": {
            "generated": evaluated.deployment.is_some(),
            "ready": ok,
            "paths": paths.relative_paths_json(),
            "artifacts": paths.relative_artifacts_json(),
            "error": evaluated.deployment_error.clone()
        },
        "updated_at": workspace.state.updated_at
    })
}

fn write_package_files(store: &Store, packages: &[Package]) -> Result<(), ModError> {
    for package in packages {
        let path = package_file_path(
            store,
            &package.manifest.mod_id,
            &package.manifest.version_text,
        );
        write_json_file(&path, &package.canonical_wrapper())?;
    }
    Ok(())
}

fn write_deployment(deployment: &Deployment) -> Result<(), ModError> {
    write_json_file(&deployment.paths.client_lobby, &deployment.client_lobby)?;
    write_json_file(
        &deployment.paths.server_config,
        &deployment.server_config,
    )?;
    write_json_file(
        &deployment.paths.join_dependencies,
        &deployment.join_dependencies,
    )?;
    Ok(())
}

fn write_state(store: &Store, state: &StoredState) -> Result<(), ModError> {
    let value = json!({
        "format": 1,
        "kind": STATE_KIND,
        "server": state.server.clone(),
        "enabled": state.enabled.clone(),
        "selected": state.selected.clone(),
        "updated_at": state.updated_at
    });
    write_json_file(&store.state_path(), &value)
}

fn write_json_file(path: &Path, value: &Value) -> Result<(), ModError> {
    let parent = path.parent().ok_or_else(|| {
        ModError::internal("目标写入路径缺少父目录")
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        ModError::internal(&format!("无法创建模组状态目录：{error}"))
    })?;
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| {
        ModError::internal(&format!("无法编码模组状态 JSON：{error}"))
    })?;
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("mod.json");
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{sequence}",
        std::process::id()
    ));
    fs::write(&temp, bytes).map_err(|error| {
        ModError::internal(&format!("无法写入模组临时文件：{error}"))
    })?;
    if path.exists() {
        let backup = parent.join(format!(
            ".{file_name}.bak-{}-{sequence}",
            std::process::id()
        ));
        if let Err(error) = fs::rename(path, &backup) {
            if let Err(cleanup) = fs::remove_file(&temp) {
                eprintln!("workbench mods temp cleanup failed: {cleanup}");
            }
            return Err(ModError::internal(&format!(
                "无法替换模组文件：{error}"
            )));
        }
        if let Err(error) = fs::rename(&temp, path) {
            if let Err(rollback) = fs::rename(&backup, path) {
                eprintln!("workbench mods backup rollback failed: {rollback}");
            }
            if let Err(cleanup) = fs::remove_file(&temp) {
                eprintln!("workbench mods temp cleanup failed: {cleanup}");
            }
            return Err(ModError::internal(&format!(
                "无法提交模组文件：{error}"
            )));
        }
        if let Err(cleanup) = fs::remove_file(&backup) {
            eprintln!("workbench mods backup cleanup failed: {cleanup}");
        }
    } else {
        fs::rename(&temp, path).map_err(|error| {
            if let Err(cleanup) = fs::remove_file(&temp) {
                eprintln!("workbench mods temp cleanup failed: {cleanup}");
            }
            ModError::internal(&format!("无法提交模组文件：{error}"))
        })?;
    }
    Ok(())
}

fn package_file_path(store: &Store, mod_id: &str, version: &str) -> PathBuf {
    store
        .packages_dir()
        .join(safe_server_key(mod_id))
        .join(format!("{}.json", safe_server_key(version)))
}

pub fn resolve_deployment_directory(
    config_path: &Path,
    requested: &str,
) -> Result<PathBuf, ModError> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Err(ModError::bad(
            "mod_deployment_invalid",
            "交付目录不能为空",
        ));
    }
    let config_dir = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let candidate = Path::new(requested);
    let candidate = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else if requested.contains('/') || requested.contains('\\') {
        config_dir.join(candidate)
    } else {
        config_dir
            .join("deploy")
            .join("servers")
            .join(safe_server_key(requested))
    };
    let canonical_config = fs::canonicalize(config_dir).map_err(|error| {
        ModError::internal(&format!("无法解析服务器配置目录：{error}"))
    })?;
    let canonical = fs::canonicalize(&candidate).map_err(|_| {
        ModError::not_found(
            "mod_deployment_not_found",
            "找不到工作台交付目录",
        )
    })?;
    if !canonical.starts_with(&canonical_config) || canonical == canonical_config {
        return Err(ModError::bad(
            "mod_deployment_invalid",
            "交付目录必须位于服务器配置目录内；外部目录请上传 server-config.json",
        ));
    }
    Ok(canonical)
}
