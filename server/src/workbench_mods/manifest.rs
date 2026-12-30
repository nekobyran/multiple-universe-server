use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path};

use serde_json::{Map, Value, json};

use super::version::{Version, VersionReq};
use super::ModError;

pub const FORMAT_VERSION: u64 = 1;
pub const DEFAULT_MODES: [u64; 4] = [100, 300, 301, 600];

const HOST_PATH_KEYS: [&str; 15] = [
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
    "directory",
    "filename",
    "root_dir",
];
const CODE_PAYLOAD_KEYS: [&str; 11] = [
    "script",
    "scripts",
    "javascript",
    "python_source",
    "source_code",
    "bytecode",
    "executable",
    "wasm",
    "native_library",
    "shared_library",
    "binary_payload",
];
const CODE_ENTRY_KINDS: [&str; 12] = [
    "script",
    "scripts",
    "executable",
    "binary",
    "wasm",
    "native",
    "plugin",
    "process",
    "shell",
    "python",
    "javascript",
    "code",
];
const EXECUTABLE_EXTENSIONS: [&str; 12] = [
    ".exe", ".dll", ".so", ".dylib", ".wasm", ".py", ".js", ".mjs", ".sh", ".bat", ".cmd", ".ps1",
];

#[derive(Clone, Debug)]
pub struct Dependency {
    pub mod_id: String,
    pub req: VersionReq,
    pub req_text: String,
    pub raw: Value,
}

#[derive(Clone, Debug)]
pub struct Capability {
    pub id: String,
    pub protocol_version: u64,
    pub required_on_join: bool,
    pub raw: Value,
}

#[derive(Clone, Debug)]
pub struct CapabilityRequirement {
    pub id: String,
    pub protocol_version: u64,
    pub side: Option<String>,
    pub raw: Value,
}

#[derive(Clone, Debug)]
pub struct Manifest {
    pub mod_id: String,
    pub name: String,
    pub version: Version,
    pub version_text: String,
    pub format_version: u64,
    pub runtime_range: VersionReq,
    pub runtime_range_text: String,
    pub side: String,
    pub requires_peer: bool,
    pub required_on_join: bool,
    pub protocol_version: u64,
    pub dependencies: Vec<Dependency>,
    pub capabilities: Vec<Capability>,
    pub capability_requirements: Vec<CapabilityRequirement>,
    pub entries: Vec<Value>,
    pub author: String,
    pub publish_scope: String,
    pub source: String,
    pub files: Vec<Value>,
    pub raw: Value,
}

impl Manifest {
    pub fn label(&self) -> String {
        format!("{}@{}", self.mod_id, self.version_text)
    }
}

#[derive(Clone, Debug)]
pub struct Package {
    pub manifest: Manifest,
    pub doc: Option<Value>,
}

impl Package {
    pub fn label(&self) -> String {
        self.manifest.label()
    }

    pub fn summary(&self) -> Value {
        let mut summary = self
            .manifest
            .raw
            .as_object()
            .cloned()
            .unwrap_or_default();
        summary.insert("source".into(), Value::String("server".into()));
        summary.insert("publish_scope".into(), Value::String("server".into()));
        summary.insert("installed".into(), Value::Bool(true));
        summary.remove("path");
        Value::Object(summary)
    }

    pub fn canonical_wrapper(&self) -> Value {
        let mut wrapper = Map::new();
        wrapper.insert("kind".into(), Value::String("astracraft.mod".into()));
        wrapper.insert("format_version".into(), json!(FORMAT_VERSION));
        wrapper.insert("manifest".into(), self.manifest.raw.clone());
        if let Some(doc) = &self.doc {
            wrapper.insert("doc".into(), doc.clone());
        }
        Value::Object(wrapper)
    }
}

pub fn parse_uploaded_package(value: &Value) -> Result<Package, ModError> {
    let object = value.as_object().ok_or_else(|| {
        ModError::bad(
            "mod_package_invalid",
            "模组包必须是 JSON 对象",
        )
    })?;
    if let Some(manifest_value) = object.get("manifest") {
        if let Some(kind) = object.get("kind").and_then(Value::as_str)
            && kind != "astracraft.mod"
        {
            return Err(ModError::bad(
                "mod_package_invalid",
                &format!("不支持的模组包类型 {kind:?}，需要 astracraft.mod"),
            ));
        }
        if let Some(version) = object.get("format_version")
            && version.as_u64() != Some(FORMAT_VERSION)
        {
            return Err(ModError::bad(
                "mod_package_invalid",
                "不支持的模组包格式版本，需要 format_version 1",
            ));
        }
        let doc = match object.get("doc").or_else(|| object.get("project")) {
            None | Some(Value::Null) => None,
            Some(Value::Object(_)) => object
                .get("doc")
                .or_else(|| object.get("project"))
                .cloned(),
            Some(Value::String(text)) => Some(serde_json::from_str::<Value>(text).map_err(|error| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("模组包内的 doc 字符串不是有效 JSON：{error}"),
                )
            })?),
            _ => {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    "模组包内的 doc 必须是对象",
                ));
            }
        };
        return parse_parts(manifest_value, doc);
    }
    if object.contains_key("mod_id") || object.contains_key("id") {
        return parse_parts(value, None);
    }
    Err(ModError::bad(
        "mod_package_invalid",
        "模组包缺少 manifest，无法识别工作台格式",
    ))
}

pub fn parse_parts(manifest_value: &Value, doc: Option<Value>) -> Result<Package, ModError> {
    let manifest = parse_manifest(manifest_value)?;
    if let Some(document) = &doc {
        validate_doc_shape(document)?;
    }
    let package = Package { manifest, doc };
    let wrapper = package.canonical_wrapper();
    scan_security(&wrapper)?;
    Ok(package)
}

fn parse_manifest(value: &Value) -> Result<Manifest, ModError> {
    let object = value.as_object().ok_or_else(|| {
        ModError::bad("mod_package_invalid", "manifest 必须是 JSON 对象")
    })?;
    let mod_id = object
        .get("mod_id")
        .or_else(|| object.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ModError::bad("mod_package_invalid", "manifest 缺少 mod_id"))?
        .to_owned();
    validate_mod_id(&mod_id, "manifest.mod_id")?;

    let name = match object.get("name") {
        Some(Value::String(name)) if !name.trim().is_empty() => name.trim().to_owned(),
        Some(Value::String(_)) | None => mod_id.clone(),
        Some(_) => {
            return Err(ModError::bad(
                "mod_package_invalid",
                "manifest.name 必须是字符串",
            ));
        }
    };
    let version_text_input = object
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ModError::bad("mod_package_invalid", "manifest 缺少 version"))?;
    let version = Version::parse(version_text_input).map_err(|error| {
        ModError::bad(
            "mod_package_invalid",
            &format!("manifest.version 无效：{error}"),
        )
    })?;
    let version_text = version.to_string();

    let format_version = match object.get("format_version") {
        None | Some(Value::Null) => FORMAT_VERSION,
        Some(value) => value
            .as_u64()
            .filter(|version| *version == FORMAT_VERSION)
            .ok_or_else(|| {
                ModError::bad(
                    "mod_package_invalid",
                    "manifest.format_version 必须为 1",
                )
            })?,
    };
    let runtime_range_text = match object.get("runtime_range") {
        None | Some(Value::Null) => "*".to_owned(),
        Some(Value::String(text)) if text.trim().is_empty() => "*".to_owned(),
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(_) => {
            return Err(ModError::bad(
                "mod_package_invalid",
                "manifest.runtime_range 必须是字符串",
            ));
        }
    };
    let runtime_range = VersionReq::parse(&runtime_range_text).map_err(|error| {
        ModError::bad(
            "mod_package_invalid",
            &format!("manifest.runtime_range 无效：{error}"),
        )
    })?;
    let side = match object.get("side") {
        None | Some(Value::Null) => "client".to_owned(),
        Some(Value::String(side)) => side.trim().to_ascii_lowercase(),
        Some(_) => {
            return Err(ModError::bad(
                "mod_package_invalid",
                "manifest.side 必须是 client、server 或 both",
            ));
        }
    };
    if !matches!(side.as_str(), "client" | "server" | "both") {
        return Err(ModError::bad(
            "mod_package_invalid",
            "manifest.side 必须是 client、server 或 both",
        ));
    }
    let requires_peer = parse_bool(object.get("requires_peer"), "manifest.requires_peer", false)?;
    let required_on_join = parse_bool(
        object.get("required_on_join"),
        "manifest.required_on_join",
        false,
    )?;
    let protocol_version = match object.get("protocol_version") {
        None | Some(Value::Null) => 1,
        Some(value) => parse_positive_u64(value).ok_or_else(|| {
            ModError::bad(
                "mod_package_invalid",
                "manifest.protocol_version 必须是正整数",
            )
        })?,
    };
    let author = optional_string(object.get("author"), "manifest.author")?.unwrap_or_default();
    let mut dependencies = Vec::new();
    let mut dependency_ids = HashSet::new();
    if let Some(raw_dependencies) = object.get("dependencies") {
        let dependencies_list = raw_dependencies.as_array().ok_or_else(|| {
            ModError::bad("mod_package_invalid", "manifest.dependencies 必须是数组")
        })?;
        for (index, raw) in dependencies_list.iter().enumerate() {
            let dependency = parse_dependency(raw, index)?;
            if dependency.mod_id == mod_id {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("manifest.dependencies[{index}] 不能依赖自身"),
                ));
            }
            if !dependency_ids.insert(dependency.mod_id.clone()) {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("manifest.dependencies[{index}] 重复依赖 {}", dependency.mod_id),
                ));
            }
            dependencies.push(dependency);
        }
    }

    let mut capabilities = Vec::new();
    let mut capability_requirements = Vec::new();
    parse_capability_list(
        object.get("provides"),
        &mut capabilities,
        false,
        protocol_version,
    )?;
    parse_capability_list(
        object.get("capabilities"),
        &mut capabilities,
        true,
        protocol_version,
    )?;
    if let Some(raw_capabilities) = object.get("capabilities") {
        for requirement in collect_inline_requirements(Some(raw_capabilities), protocol_version)? {
            push_requirement(&mut capability_requirements, requirement);
        }
    }
    if let Some(single) = object.get("capability") {
        parse_single_capability(
            single,
            &mut capabilities,
            &mut capability_requirements,
            protocol_version,
        )?;
    }
    for key in [
        "requires_capabilities",
        "required_capabilities",
        "capability_requirements",
    ] {
        parse_requirement_list(
            object.get(key),
            protocol_version,
            &mut capability_requirements,
        )?;
    }

    let entries = match object.get("entries") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(entries)) => normalize_entries(entries, "manifest.entries")?,
        Some(_) => {
            return Err(ModError::bad(
                "mod_package_invalid",
                "manifest.entries 必须是数组",
            ));
        }
    };
    let files = match object.get("files") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(files)) => {
            for (index, file) in files.iter().enumerate() {
                if !file.is_object() {
                    return Err(ModError::bad(
                        "mod_package_invalid",
                        &format!("manifest.files[{index}] 必须是对象"),
                    ));
                }
            }
            files.clone()
        }
        Some(_) => {
            return Err(ModError::bad(
                "mod_package_invalid",
                "manifest.files 必须是数组",
            ));
        }
    };

    let mut raw = object.clone();
    raw.insert("mod_id".into(), Value::String(mod_id.clone()));
    raw.insert("name".into(), Value::String(name.clone()));
    raw.insert("version".into(), Value::String(version_text.clone()));
    raw.insert("format_version".into(), json!(FORMAT_VERSION));
    raw.insert(
        "runtime_range".into(),
        Value::String(runtime_range_text.clone()),
    );
    raw.insert("side".into(), Value::String(side.clone()));
    raw.insert("requires_peer".into(), Value::Bool(requires_peer));
    raw.insert("required_on_join".into(), Value::Bool(required_on_join));
    raw.insert("protocol_version".into(), json!(protocol_version));
    raw.insert(
        "dependencies".into(),
        Value::Array(dependencies.iter().map(|dep| dep.raw.clone()).collect()),
    );
    if !capabilities.is_empty() || raw.contains_key("provides") {
        raw.insert(
            "capabilities".into(),
            Value::Array(capabilities.iter().map(|item| item.raw.clone()).collect()),
        );
    }
    if !capability_requirements.is_empty() || raw.contains_key("requires_capabilities") {
        raw.insert(
            "requires_capabilities".into(),
            Value::Array(
                capability_requirements
                    .iter()
                    .map(|item| item.raw.clone())
                    .collect(),
            ),
        );
    }
    raw.insert("entries".into(), Value::Array(entries.clone()));
    raw.insert("author".into(), Value::String(author.clone()));
    raw.insert("publish_scope".into(), Value::String("server".into()));
    raw.insert("source".into(), Value::String("server".into()));
    raw.insert("files".into(), Value::Array(files.clone()));
    raw.remove("installed");
    raw.remove("path");

    Ok(Manifest {
        mod_id,
        name,
        version,
        version_text,
        format_version,
        runtime_range,
        runtime_range_text,
        side,
        requires_peer,
        required_on_join,
        protocol_version,
        dependencies,
        capabilities,
        capability_requirements,
        entries,
        author,
        publish_scope: "server".into(),
        source: "server".into(),
        files,
        raw: Value::Object(raw),
    })
}

fn parse_dependency(raw: &Value, index: usize) -> Result<Dependency, ModError> {
    match raw {
        Value::String(text) => {
            let text = text.trim();
            let (id, requirement) = match text.rsplit_once('@') {
                Some((id, requirement))
                    if !id.trim().is_empty() && !requirement.trim().is_empty() =>
                {
                    (id.trim().to_owned(), requirement.trim().to_owned())
                }
                _ => (text.to_owned(), "*".to_owned()),
            };
            validate_mod_id(&id, &format!("manifest.dependencies[{index}]"))?;
            let req = VersionReq::parse(&requirement).map_err(|error| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("manifest.dependencies[{index}] 版本范围无效：{error}"),
                )
            })?;
            Ok(Dependency {
                mod_id: id,
                req,
                req_text: requirement,
                raw: raw.clone(),
            })
        }
        Value::Object(map) => {
            let id = map
                .get("mod_id")
                .or_else(|| map.get("id"))
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    ModError::bad(
                        "mod_package_invalid",
                        &format!("manifest.dependencies[{index}] 缺少 mod_id"),
                    )
                })?
                .to_owned();
            validate_mod_id(&id, &format!("manifest.dependencies[{index}].mod_id"))?;
            let (requirement, from_version) =
                if let Some(value) = map.get("version_req").or_else(|| map.get("req")) {
                    (
                        value
                            .as_str()
                            .ok_or_else(|| {
                                ModError::bad(
                                    "mod_package_invalid",
                                    &format!("manifest.dependencies[{index}].version_req 必须是字符串"),
                                )
                            })?
                            .trim()
                            .to_owned(),
                        false,
                    )
                } else if let Some(value) = map
                    .get("range")
                    .or_else(|| map.get("version_requirement"))
                {
                    (
                        value
                            .as_str()
                            .ok_or_else(|| {
                                ModError::bad(
                                    "mod_package_invalid",
                                    &format!("manifest.dependencies[{index}] 版本范围必须是字符串"),
                                )
                            })?
                            .trim()
                            .to_owned(),
                        false,
                    )
                } else if let Some(value) = map.get("version") {
                    (
                        value
                            .as_str()
                            .ok_or_else(|| {
                                ModError::bad(
                                    "mod_package_invalid",
                                    &format!("manifest.dependencies[{index}].version 必须是字符串"),
                                )
                            })?
                            .trim()
                            .to_owned(),
                        true,
                    )
                } else {
                    ("*".to_owned(), false)
                };
            let requirement = if requirement.is_empty() {
                "*".to_owned()
            } else {
                requirement
            };
            let starts_with_operator = requirement
                .chars()
                .next()
                .is_some_and(|ch| matches!(ch, '^' | '~' | '=' | '>' | '<' | '*'));
            let normalized_req = if from_version && !starts_with_operator {
                match Version::parse(&requirement) {
                    Ok(version) => format!("={version}"),
                    Err(_) => requirement.clone(),
                }
            } else {
                requirement.clone()
            };
            let req = VersionReq::parse(&normalized_req).map_err(|error| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("manifest.dependencies[{index}] 版本范围无效：{error}"),
                )
            })?;
            let mut canonical = map.clone();
            canonical.insert("mod_id".into(), Value::String(id.clone()));
            canonical.insert("version_req".into(), Value::String(normalized_req.clone()));
            Ok(Dependency {
                mod_id: id,
                req,
                req_text: normalized_req,
                raw: Value::Object(canonical),
            })
        }
        _ => Err(ModError::bad(
            "mod_package_invalid",
            &format!("manifest.dependencies[{index}] 必须是字符串或对象"),
        )),
    }
}

fn parse_capability_list(
    value: Option<&Value>,
    capabilities: &mut Vec<Capability>,
    allow_requirement_entries: bool,
    default_protocol: u64,
) -> Result<(), ModError> {
    let Some(value) = value else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }
    let list = value.as_array().ok_or_else(|| {
        ModError::bad("mod_package_invalid", "manifest.capabilities 必须是数组")
    })?;
    for (index, raw) in list.iter().enumerate() {
        if allow_requirement_entries && capability_is_requirement(raw) {
            continue;
        }
        push_capability(
            capabilities,
            parse_capability(raw, index, default_protocol)?,
        );
    }
    Ok(())
}

fn parse_single_capability(
    raw: &Value,
    capabilities: &mut Vec<Capability>,
    requirements: &mut Vec<CapabilityRequirement>,
    default_protocol: u64,
) -> Result<(), ModError> {
    if capability_is_requirement(raw) {
        push_requirement(
            requirements,
            parse_capability_requirement(raw, 0, default_protocol)?,
        );
    } else {
        push_capability(capabilities, parse_capability(raw, 0, default_protocol)?);
    }
    Ok(())
}

fn parse_capability(
    raw: &Value,
    index: usize,
    default_protocol: u64,
) -> Result<Capability, ModError> {
    match raw {
        Value::String(id) => {
            let id = id.trim();
            if id.is_empty() {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("manifest.capabilities[{index}] 缺少能力标识"),
                ));
            }
            Ok(Capability {
                id: id.to_owned(),
                protocol_version: default_protocol,
                required_on_join: false,
                raw: json!({
                    "id": id,
                    "protocol_version": default_protocol,
                    "required_on_join": false
                }),
            })
        }
        Value::Object(map) => {
            let id = capability_id(map).ok_or_else(|| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("manifest.capabilities[{index}] 缺少能力标识"),
                )
            })?;
            let protocol_version = parse_optional_protocol(map, index, default_protocol)?;
            let required_on_join = parse_bool(
                map.get("required_on_join"),
                &format!("manifest.capabilities[{index}].required_on_join"),
                false,
            )?;
            let mut canonical = map.clone();
            canonical.insert("id".into(), Value::String(id.clone()));
            canonical.insert("protocol_version".into(), json!(protocol_version));
            Ok(Capability {
                id,
                protocol_version,
                required_on_join,
                raw: Value::Object(canonical),
            })
        }
        _ => Err(ModError::bad(
            "mod_package_invalid",
            &format!("manifest.capabilities[{index}] 必须是字符串或对象"),
        )),
    }
}

fn parse_requirement_list(
    value: Option<&Value>,
    default_protocol: u64,
    requirements: &mut Vec<CapabilityRequirement>,
) -> Result<(), ModError> {
    let Some(value) = value else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }
    let list = value.as_array().ok_or_else(|| {
        ModError::bad(
            "mod_package_invalid",
            "manifest.requires_capabilities 必须是数组",
        )
    })?;
    for (index, raw) in list.iter().enumerate() {
        push_requirement(
            requirements,
            parse_capability_requirement(raw, index, default_protocol)?,
        );
    }
    Ok(())
}

fn parse_capability_requirement(
    raw: &Value,
    index: usize,
    default_protocol: u64,
) -> Result<CapabilityRequirement, ModError> {
    match raw {
        Value::String(id) => {
            let id = id.trim();
            if id.is_empty() {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("能力依赖[{index}]为空"),
                ));
            }
            Ok(CapabilityRequirement {
                id: id.to_owned(),
                protocol_version: default_protocol,
                side: None,
                raw: raw.clone(),
            })
        }
        Value::Object(map) => {
            let id = capability_id(map).ok_or_else(|| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("能力依赖[{index}]缺少能力标识"),
                )
            })?;
            let protocol_version = parse_optional_protocol(map, index, default_protocol)?;
            let side = map
                .get("side")
                .or_else(|| map.get("target_side"))
                .and_then(Value::as_str)
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| matches!(value.as_str(), "client" | "server" | "both"));
            let mut canonical = map.clone();
            canonical.insert("id".into(), Value::String(id.clone()));
            canonical.insert("protocol_version".into(), json!(protocol_version));
            Ok(CapabilityRequirement {
                id,
                protocol_version,
                side,
                raw: Value::Object(canonical),
            })
        }
        _ => Err(ModError::bad(
            "mod_package_invalid",
            &format!("能力依赖[{index}]必须是字符串或对象"),
        )),
    }
}

fn collect_inline_requirements(
    raw_capabilities: Option<&Value>,
    default_protocol: u64,
) -> Result<Vec<CapabilityRequirement>, ModError> {
    let Some(Value::Array(list)) = raw_capabilities else {
        return Ok(Vec::new());
    };
    let mut requirements = Vec::new();
    for (index, raw) in list.iter().enumerate() {
        if capability_is_requirement(raw) {
            requirements.push(parse_capability_requirement(
                raw,
                index,
                default_protocol,
            )?);
        }
    }
    Ok(requirements)
}

fn push_capability(target: &mut Vec<Capability>, capability: Capability) {
    if !target.iter().any(|existing| {
        existing.id == capability.id
            && existing.protocol_version == capability.protocol_version
            && existing.required_on_join == capability.required_on_join
    }) {
        target.push(capability);
    }
}

fn push_requirement(target: &mut Vec<CapabilityRequirement>, requirement: CapabilityRequirement) {
    if !target.iter().any(|existing| {
        existing.id == requirement.id
            && existing.protocol_version == requirement.protocol_version
            && existing.side == requirement.side
    }) {
        target.push(requirement);
    }
}

fn capability_is_requirement(raw: &Value) -> bool {
    let Some(map) = raw.as_object() else {
        return false;
    };
    if map.get("required").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    matches!(
        map.get("direction")
            .or_else(|| map.get("role"))
            .or_else(|| map.get("mode"))
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("require" | "requires" | "required" | "consumer" | "need")
    )
}

fn capability_id(map: &Map<String, Value>) -> Option<String> {
    for key in ["id", "capability", "capability_id", "name", "key"] {
        if let Some(value) = map.get(key).and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn parse_optional_protocol(
    map: &Map<String, Value>,
    index: usize,
    default_protocol: u64,
) -> Result<u64, ModError> {
    match map
        .get("protocol_version")
        .or_else(|| map.get("protocol"))
        .or_else(|| map.get("protocol_ver"))
    {
        None | Some(Value::Null) => Ok(default_protocol),
        value => parse_positive_u64(value.unwrap()).ok_or_else(|| {
            ModError::bad(
                "mod_package_invalid",
                &format!("capability[{index}].protocol_version 必须是正整数"),
            )
        }),
    }
}

fn normalize_entries(entries: &[Value], context: &str) -> Result<Vec<Value>, ModError> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let map = entry.as_object().ok_or_else(|| {
            ModError::bad(
                "mod_package_invalid",
                &format!("{context}[{index}] 必须是对象"),
            )
        })?;
        let id = map
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("{context}[{index}] 缺少入口 id"),
                )
            })?
            .to_owned();
        let kind = map
            .get("kind")
            .or_else(|| map.get("type"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
            .ok_or_else(|| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("{context}[{index}] ({id}) 缺少入口 kind"),
                )
            })?
            .to_owned();
        if CODE_ENTRY_KINDS.contains(&kind.to_ascii_lowercase().as_str()) {
            return Err(ModError::bad(
                "mod_executable_forbidden",
                &format!("入口 {id:?} 声明了可执行类型 {kind:?}，服务端只接受声明式模组"),
            ));
        }
        if !seen.insert(id.clone()) {
            return Err(ModError::bad(
                "mod_package_invalid",
                &format!("{context}[{index}] 重复入口 id {id:?}"),
            ));
        }
        if let Some(path) = map.get("path").and_then(Value::as_str) {
            validate_relative_path(path, &format!("{context}[{index}].path"))?;
        }
        let mut canonical = map.clone();
        canonical.insert("id".into(), Value::String(id));
        if !canonical.contains_key("kind") {
            canonical.insert("kind".into(), Value::String(kind));
        }
        normalized.push(Value::Object(canonical));
    }
    Ok(normalized)
}

pub fn validate_mod_id(id: &str, context: &str) -> Result<(), ModError> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
    {
        return Err(ModError::bad(
            "mod_package_invalid",
            &format!("{context} 只能使用 1-128 个 ASCII 字母、数字、_、-、. 或 :"),
        ));
    }
    Ok(())
}

pub fn parse_bool(
    value: Option<&Value>,
    context: &str,
    default: bool,
) -> Result<bool, ModError> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ModError::bad(
            "mod_package_invalid",
            &format!("{context} 必须是布尔值"),
        )),
    }
}

fn parse_positive_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64().filter(|number| *number > 0),
        Value::String(text) => text.trim().parse::<u64>().ok().filter(|number| *number > 0),
        _ => None,
    }
}

fn optional_string(value: Option<&Value>, context: &str) -> Result<Option<String>, ModError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ModError::bad(
            "mod_package_invalid",
            &format!("{context} 必须是字符串"),
        )),
    }
}

fn validate_doc_shape(doc: &Value) -> Result<(), ModError> {
    let object = doc.as_object().ok_or_else(|| {
        ModError::bad("mod_package_invalid", "模组文档必须是 JSON 对象")
    })?;
    if let Some(spawn) = object.get("spawn")
        && !(spawn
            .as_array()
            .is_some_and(|values| values.len() == 3 && values.iter().all(Value::is_number)))
    {
        return Err(ModError::bad(
            "mod_package_invalid",
            "document.spawn 必须是三个数字",
        ));
    }
    if let Some(modes) = object.get("modes")
        && !modes.is_null()
    {
        let list = modes.as_array().ok_or_else(|| {
            ModError::bad("mod_package_invalid", "document.modes 必须是数组")
        })?;
        let mut seen = BTreeSet::new();
        for (index, value) in list.iter().enumerate() {
            let mode = value.as_u64().ok_or_else(|| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("document.modes[{index}] 必须是非负整数"),
                )
            })?;
            if !seen.insert(mode) {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("document.modes[{index}] 重复模式 {mode}"),
                ));
            }
        }
    }
    for key in ["materials", "modules", "assets"] {
        if let Some(value) = object.get(key)
            && !value.is_null()
            && !value.is_array()
        {
            return Err(ModError::bad(
                "mod_package_invalid",
                &format!("document.{key} 必须是数组"),
            ));
        }
    }
    if let Some(entries) = object.get("entries")
        && !entries.is_null()
    {
        let list = entries.as_array().ok_or_else(|| {
            ModError::bad("mod_package_invalid", "document.entries 必须是数组")
        })?;
        normalize_entries(list, "document.entries")?;
    }
    let mut entity_ids = HashSet::new();
    if let Some(entities) = object.get("entities")
        && !entities.is_null()
    {
        let list = entities.as_array().ok_or_else(|| {
            ModError::bad("mod_package_invalid", "document.entities 必须是数组")
        })?;
        for (index, entity) in list.iter().enumerate() {
            let map = entity.as_object().ok_or_else(|| {
                ModError::bad(
                    "mod_package_invalid",
                    &format!("document.entities[{index}] 必须是对象"),
                )
            })?;
            let id = map
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    ModError::bad(
                        "mod_package_invalid",
                        &format!("document.entities[{index}] 缺少 id"),
                    )
                })?
                .to_owned();
            if !entity_ids.insert(id.clone()) {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("document.entities[{index}] 重复 id {id:?}"),
                ));
            }
            let kind = map.get("kind").and_then(Value::as_str).unwrap_or("");
            if !matches!(kind, "block" | "ring" | "module") {
                return Err(ModError::bad(
                    "mod_package_invalid",
                    &format!("实体 {id:?} 的 kind 必须是 block、ring 或 module"),
                ));
            }
            if kind == "ring" {
                if !map
                    .get("position")
                    .and_then(Value::as_array)
                    .is_some_and(|values| {
                        values.len() == 3
                            && values
                                .iter()
                                .all(|value| value.as_f64().is_some_and(f64::is_finite))
                    })
                {
                    return Err(ModError::bad(
                        "mod_package_invalid",
                        &format!("光圈 {id:?} 的 position 必须是三个数字"),
                    ));
                }
                if !map
                    .get("radius")
                    .and_then(Value::as_f64)
                    .is_some_and(|radius| radius.is_finite() && radius > 0.0)
                {
                    return Err(ModError::bad(
                        "mod_package_invalid",
                        &format!("光圈 {id:?} 的 radius 必须是正数"),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn scan_security(value: &Value) -> Result<(), ModError> {
    scan_security_inner(value, false)
}

fn scan_security_inner(value: &Value, files_context: bool) -> Result<(), ModError> {
    match value {
        Value::Object(map) => {
            if let Some(kind) = map.get("kind").or_else(|| map.get("type")).and_then(Value::as_str)
                && CODE_ENTRY_KINDS.contains(&kind.to_ascii_lowercase().as_str())
            {
                return Err(ModError::bad(
                    "mod_executable_forbidden",
                    &format!("模组声明了可执行类型 {kind:?}，服务端只接受声明式内容"),
                ));
            }
            if object_is_original(map) {
                if inline_inventory(map) {
                    return Err(ModError::bad(
                        "mod_original_asset_forbidden",
                        "模组包不能内嵌原始游戏素材，只可保留原素材标识引用",
                    ));
                }
                if files_context {
                    return Err(ModError::bad(
                        "mod_original_asset_forbidden",
                        "模组包不能上传原始游戏素材文件",
                    ));
                }
            }
            for (key, child) in map {
                let key_lower = key.to_ascii_lowercase();
                if CODE_PAYLOAD_KEYS.contains(&key_lower.as_str())
                    && !child.is_null()
                    && child.as_str() != Some("")
                    && child.as_bool() != Some(false)
                {
                    return Err(ModError::bad(
                        "mod_executable_forbidden",
                        &format!("模组包包含可执行字段 {key:?}，服务端不会运行上传代码"),
                    ));
                }
                if let Some(text) = child.as_str() {
                    let allowed_local_route = matches!(
                        key_lower.as_str(),
                        "href" | "route" | "link" | "icon" | "command"
                    ) && text.starts_with('/')
                        && !text.starts_with("//")
                        && !text.contains('\\')
                        && !text.contains("..");
                    if looks_like_host_path(text) && !allowed_local_route {
                        return Err(ModError::bad(
                            "mod_package_invalid",
                            &format!("模组包字段 {key:?} 不能包含本机绝对路径或私有路径"),
                        ));
                    }
                    if (files_context
                        || HOST_PATH_KEYS.contains(&key_lower.as_str()))
                        && looks_like_executable_file(text)
                    {
                        return Err(ModError::bad(
                            "mod_executable_forbidden",
                            &format!("模组包字段 {key:?} 不能包含可执行文件"),
                        ));
                    }
                    if key_lower == "path" {
                        validate_relative_path(text, "模组包 path")?;
                    }
                }
                let child_files_context = files_context
                    || (key_lower == "files" && child.is_array())
                    || (key_lower == "files" && child.is_object());
                scan_security_inner(child, child_files_context)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                scan_security_inner(item, files_context)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_relative_path(text: &str, context: &str) -> Result<(), ModError> {
    if text.is_empty() || looks_like_host_path(text) || text.contains('\0') {
        return Err(ModError::bad(
            "mod_package_invalid",
            &format!("{context} 必须是包内相对路径"),
        ));
    }
    if text == ".."
        || text.starts_with("../")
        || text.starts_with("..\\")
        || text.contains("/../")
        || text.contains("\\..\\")
        || text.ends_with("/..")
        || text.ends_with("\\..")
    {
        return Err(ModError::bad(
            "mod_package_invalid",
            &format!("{context} 不能跳出模组包目录"),
        ));
    }
    let path = Path::new(text);
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return Err(ModError::bad(
            "mod_package_invalid",
            &format!("{context} 不能跳出模组包目录"),
        ));
    }
    Ok(())
}

fn object_is_original(map: &Map<String, Value>) -> bool {
    if map.get("builtin").and_then(Value::as_bool) == Some(true)
        || map.get("original").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    let mut marker = String::new();
    for key in ["source", "origin", "asset_source", "asset_type", "kind", "asset_kind"] {
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            if !looks_like_host_path(text) {
                marker.push(' ');
                marker.push_str(&text.to_ascii_lowercase());
            }
        }
    }
    ["original", "builtin", "built-in", "game", "official", "reference", "archive"]
        .iter()
        .any(|word| {
            marker
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .any(|part| part == *word)
        })
}

fn inline_inventory(map: &Map<String, Value>) -> bool {
    for key in ["data", "base64", "content_base64"] {
        if map
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
        {
            return true;
        }
    }
    if map
        .get("bytes")
        .and_then(Value::as_array)
        .is_some_and(|bytes| !bytes.is_empty())
    {
        return true;
    }
    map.get("content")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
}

pub fn looks_like_host_path(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    let bytes = value.as_bytes();
    let windows_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let unc = value.starts_with("\\\\") || value.starts_with("//");
    let absolute_posix = value.starts_with('/') && !value.starts_with("//");
    windows_drive || unc || absolute_posix
}

fn looks_like_executable_file(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    EXECUTABLE_EXTENSIONS
        .iter()
        .any(|extension| lower.ends_with(*extension))
}

pub fn entry_kind(entry: &Value) -> String {
    entry
        .get("kind")
        .or_else(|| entry.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

pub fn entry_is_ui(entry: &Value) -> bool {
    let kind = entry_kind(entry);
    if matches!(
        kind.as_str(),
        "ui"
            | "home"
            | "homepage"
            | "interface"
            | "menu"
            | "main_menu"
            | "mainmenu"
            | "panel"
            | "screen"
            | "hud"
            | "theme"
            | "store"
            | "shop"
            | "lobby"
            | "client_ui"
            | "server_ui"
            | "custom_home"
    ) {
        return true;
    }
    if entry.get("ui").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    for key in ["surface", "runtime", "target"] {
        if let Some(value) = entry.get(key).and_then(Value::as_str) {
            if matches!(
                value.to_ascii_lowercase().as_str(),
                "ui" | "interface" | "menu" | "home" | "client_ui" | "server_ui"
            ) {
                return true;
            }
        }
    }
    false
}

pub fn entry_is_function(entry: &Value) -> bool {
    if entry_is_ui(entry) {
        return false;
    }
    let kind = entry_kind(entry);
    matches!(
        kind.as_str(),
        "function"
            | "feature"
            | "service"
            | "api"
            | "command"
            | "gameplay"
            | "network"
            | "action"
            | "event"
            | "rule"
            | "capability"
    ) || entry.get("function").is_some()
}
