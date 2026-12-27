use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

use base64::Engine;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::cleanup;
use crate::mcp::cache::MetadataCache;
use crate::mcp::capability;
use crate::mcp::module_snapshot::{ModuleSnapshot, ModuleSnapshotStore};
use crate::mcp::registry::{OpSpec, ToolDef, audit_tool_denial, capability_denial};
use crate::odoo::config::{OdooEnvConfig, OdooInstanceConfig, load_odoo_env};
use crate::odoo::types::OdooError;
use crate::odoo::unified_client::OdooClient;
use crate::odoo::version::OdooVersion;

const DEFAULT_MAX_REPORT_BYTES: usize = 10 * 1024 * 1024;
const ABSOLUTE_MAX_REPORT_BYTES: usize = 50 * 1024 * 1024;

fn max_report_bytes() -> Result<usize, OdooError> {
    let value = std::env::var("ODOO_MAX_REPORT_BYTES")
        .ok()
        .map(|raw| raw.parse::<usize>())
        .transpose()
        .map_err(|_| OdooError::InvalidResponse("ODOO_MAX_REPORT_BYTES must be an integer".into()))?
        .unwrap_or(DEFAULT_MAX_REPORT_BYTES);
    if !(1..=ABSOLUTE_MAX_REPORT_BYTES).contains(&value) {
        return Err(OdooError::InvalidResponse(format!(
            "ODOO_MAX_REPORT_BYTES must be between 1 and {ABSOLUTE_MAX_REPORT_BYTES}"
        )));
    }
    Ok(value)
}

fn enforce_report_size(size: usize, limit: usize) -> Result<(), OdooError> {
    if size > limit {
        return Err(OdooError::InvalidResponse(format!(
            "Report response exceeds the configured {limit}-byte limit"
        )));
    }
    Ok(())
}

/// Shared state: parsed env + instantiated clients per instance.
/// Supports both Odoo 19+ (JSON-2 API) and Odoo < 19 (JSON-RPC).
/// The env is wrapped in RwLock to support hot-reload when instances.json changes.
#[derive(Clone)]
pub struct OdooClientPool {
    env: Arc<RwLock<OdooEnvConfig>>,
    clients: Arc<Mutex<HashMap<String, OdooClient>>>,
    pub metadata_cache: MetadataCache,
    pub(crate) module_snapshots: ModuleSnapshotStore,
}

impl OdooClientPool {
    pub fn from_env() -> anyhow::Result<Self> {
        let env = load_odoo_env()?;
        Ok(Self {
            env: Arc::new(RwLock::new(env)),
            clients: Arc::new(Mutex::new(HashMap::new())),
            metadata_cache: MetadataCache::new(),
            module_snapshots: ModuleSnapshotStore::from_env(),
        })
    }

    #[cfg(test)]
    pub(crate) fn from_config(env: OdooEnvConfig) -> Self {
        Self {
            env: Arc::new(RwLock::new(env)),
            clients: Arc::new(Mutex::new(HashMap::new())),
            metadata_cache: MetadataCache::new(),
            module_snapshots: ModuleSnapshotStore::memory(),
        }
    }

    pub async fn get(&self, instance: &str) -> anyhow::Result<OdooClient> {
        let canonical_name = self.resolve_instance_name(instance)?;

        {
            let guard = self.clients.lock().await;
            if let Some(c) = guard.get(&canonical_name) {
                return Ok(c.clone());
            }
        }

        // Read config under lock (no await while lock is held)
        let client = {
            let env = self
                .env
                .read()
                .map_err(|e| anyhow::anyhow!("Instance config lock poisoned: {e}"))?;
            let cfg = env
                .instances
                .get(&canonical_name)
                .ok_or_else(|| anyhow::anyhow!("Unknown Odoo instance '{canonical_name}'"))?;
            OdooClient::new(cfg)?
        };

        let mut guard = self.clients.lock().await;
        guard.insert(canonical_name, client.clone());
        Ok(client)
    }

    /// Non-secret summary of every configured instance, sorted by name.
    pub fn instance_summaries(&self) -> Vec<Value> {
        let Ok(env) = self.env.read() else {
            return Vec::new();
        };
        let mut summaries: Vec<(&String, &OdooInstanceConfig)> = env.instances.iter().collect();
        summaries.sort_by(|a, b| a.0.cmp(b.0));
        summaries
            .into_iter()
            .map(|(name, cfg)| {
                json!({
                    "name": name,
                    "version": cfg.version,
                    "readOnly": cfg.read_only,
                    "tags": cfg.tags,
                })
            })
            .collect()
    }

    pub fn instance_names(&self) -> Vec<String> {
        self.env
            .read()
            .map(|env| env.instances.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn all_instances_read_only(&self) -> bool {
        self.env
            .read()
            .map(|env| !env.instances.is_empty() && env.instances.values().all(|cfg| cfg.read_only))
            .unwrap_or(false)
    }

    pub fn instance_is_read_only(&self, instance: &str) -> bool {
        self.resolve_instance_name(instance)
            .ok()
            .and_then(|name| {
                self.env
                    .read()
                    .ok()
                    .and_then(|env| env.instances.get(&name).map(|cfg| cfg.read_only))
            })
            .unwrap_or(false)
    }

    pub(crate) fn instance_config(
        &self,
        instance: &str,
    ) -> Result<crate::odoo::config::OdooInstanceConfig, OdooError> {
        let name = self
            .resolve_instance_name(instance)
            .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
        self.env
            .read()
            .map_err(|e| OdooError::InvalidResponse(format!("Instance config lock poisoned: {e}")))?
            .instances
            .get(&name)
            .cloned()
            .ok_or_else(|| OdooError::InvalidResponse(format!("Unknown Odoo instance '{name}'")))
    }

    pub fn resolve_instance_name(&self, requested: &str) -> anyhow::Result<String> {
        let env = self
            .env
            .read()
            .map_err(|e| anyhow::anyhow!("Instance config lock poisoned: {e}"))?;
        resolve_instance_name_from_env(&env, requested)
    }

    fn apply_instance_tool_config(
        &self,
        instance: &str,
        tool: &ToolDef,
        args: Value,
    ) -> Result<Value, OdooError> {
        let instance_config = self
            .env
            .read()
            .ok()
            .and_then(|env| env.instances.get(instance).cloned());

        if instance_config
            .as_ref()
            .is_some_and(|cfg| cfg.read_only && is_mutating_op(&tool.op.op_type))
        {
            audit_tool_denial(instance, tool, "read_only", "");
            return Err(OdooError::InvalidResponse(format!(
                "Tool '{}' is disabled for read-only instance '{instance}'",
                tool.name
            )));
        }

        let tool_config = instance_config.and_then(|cfg| cfg.tool_config);

        let Some(tool_config) = tool_config else {
            return Ok(args);
        };

        if tool_config.is_tool_disabled(&tool.name) {
            audit_tool_denial(instance, tool, "tool_disabled", "");
            return Err(OdooError::InvalidResponse(format!(
                "Tool '{}' is disabled for instance '{instance}'",
                tool.name
            )));
        }

        let Some(defaults) = tool_config.tool_defaults(&tool.name) else {
            return Ok(args);
        };

        if !defaults.is_object() {
            return Err(OdooError::InvalidResponse(format!(
                "Tool '{}' defaults for instance '{instance}' must be a JSON object",
                tool.name
            )));
        }

        Ok(deep_merge_values(defaults.clone(), args))
    }

    fn execute_allowed(&self, instance: &str, model: &str, method: &str) -> bool {
        self.resolve_instance_name(instance)
            .ok()
            .and_then(|name| {
                self.env
                    .read()
                    .ok()
                    .and_then(|env| env.instances.get(&name).cloned())
            })
            .and_then(|cfg| cfg.tool_config)
            .is_some_and(|config| {
                config.execute_allowlist.iter().any(|entry| {
                    entry.model == model && entry.methods.iter().any(|allowed| allowed == method)
                })
            })
    }

    pub fn disabled_packs(&self, instance: &str) -> Vec<String> {
        self.resolve_instance_name(instance)
            .ok()
            .and_then(|name| {
                self.env
                    .read()
                    .ok()
                    .and_then(|env| env.instances.get(&name).cloned())
            })
            .and_then(|config| config.tool_config)
            .map(|config| config.disabled_packs)
            .unwrap_or_default()
    }

    /// Configured version wins, then what the server reported, then a guess from the client kind.
    pub async fn odoo_version(&self, instance: &str) -> OdooVersion {
        if let Some(version) = self
            .instance_config(instance)
            .ok()
            .and_then(|config| config.version)
            .as_deref()
            .and_then(OdooVersion::parse)
        {
            return version;
        }
        if let Some(version) = self
            .module_snapshot(instance)
            .await
            .detected_version
            .as_deref()
            .and_then(OdooVersion::parse)
        {
            return version;
        }
        let legacy = self
            .get(instance)
            .await
            .is_ok_and(|client| client.is_legacy());
        OdooVersion {
            major: if legacy { 18 } else { 19 },
            minor: 0,
        }
    }

    pub async fn module_snapshot(&self, instance: &str) -> ModuleSnapshot {
        let canonical = match self.resolve_instance_name(instance) {
            Ok(canonical) => canonical,
            Err(error) => {
                return self
                    .module_snapshots
                    .failure(instance, &error.to_string())
                    .await;
            }
        };
        if let Some(snapshot) = self.module_snapshots.fresh(&canonical).await {
            return snapshot;
        }
        if let Ok(snapshot) = self.refresh_module_snapshot(&canonical).await {
            return snapshot;
        }
        self.module_snapshots
            .get(&canonical)
            .await
            .expect("failed module refresh always records a stale snapshot")
    }

    pub async fn refresh_module_snapshot(
        &self,
        instance: &str,
    ) -> Result<ModuleSnapshot, OdooError> {
        let canonical = self
            .resolve_instance_name(instance)
            .map_err(|error| OdooError::InvalidResponse(error.to_string()))?;
        let config = self.instance_config(&canonical)?;
        let result = async {
            let client = self
                .get(&canonical)
                .await
                .map_err(|error| OdooError::InvalidResponse(error.to_string()))?;
            // shortcut: version_info failure is non-fatal; edition then falls back to web_enterprise.
            let info = client.version_info().await.ok();
            let modules = client
                .search_read(
                    "ir.module.module",
                    Some(json!([["state", "=", "installed"]])),
                    Some(vec!["name".to_string()]),
                    None,
                    None,
                    Some("name asc".to_string()),
                    None,
                )
                .await?;
            Ok::<_, OdooError>((modules, info))
        }
        .await;

        match result {
            Ok((value, info)) => {
                let modules: Result<BTreeSet<String>, OdooError> = value
                    .as_array()
                    .ok_or_else(|| {
                        OdooError::InvalidResponse(
                            "Expected installed modules to be an array".to_string(),
                        )
                    })
                    .map(|records| {
                        records
                            .iter()
                            .filter_map(|record| record.get("name").and_then(Value::as_str))
                            .map(str::to_string)
                            .collect()
                    });
                let modules = match modules {
                    Ok(modules) => modules,
                    Err(error) => {
                        self.module_snapshots
                            .failure(&canonical, &error.to_string())
                            .await;
                        return Err(error);
                    }
                };
                let edition = config
                    .extra
                    .get("edition")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        if info.as_ref().is_some_and(|info| info.enterprise_marker)
                            || modules.contains("web_enterprise")
                        {
                            "enterprise".to_string()
                        } else {
                            "community".to_string()
                        }
                    });
                Ok(self
                    .module_snapshots
                    .success(
                        &canonical,
                        config.version,
                        info.map(|info| info.server_version),
                        edition,
                        modules,
                    )
                    .await)
            }
            Err(error) => {
                self.module_snapshots
                    .failure(&canonical, &error.to_string())
                    .await;
                Err(error)
            }
        }
    }

    /// Hot-reload instances from ODOO_INSTANCES_JSON.
    /// Called by the config server when instances.json is saved via the Config UI.
    /// Clears cached clients so next call creates fresh ones with the new config.
    pub async fn reload(&self) {
        match load_odoo_env() {
            Ok(new_env) => {
                let count = new_env.instances.len();
                // Write lock scope — must NOT hold std::sync lock across .await
                let write_ok = match self.env.write() {
                    Ok(mut env) => {
                        *env = new_env;
                        true
                    }
                    Err(e) => {
                        warn!("OdooClientPool: lock poisoned during reload: {e}");
                        false
                    }
                };
                if write_ok {
                    // Lock is released before this .await
                    self.clients.lock().await.clear();
                    self.module_snapshots.mark_all_stale().await;
                    info!("OdooClientPool: hot-reloaded {} instance(s)", count);
                }
            }
            Err(e) => {
                warn!(
                    "OdooClientPool: reload failed, keeping current config: {}",
                    e
                );
            }
        }
    }
}

pub async fn call_tool(
    pool: &OdooClientPool,
    tool: &ToolDef,
    args: Value,
) -> Result<Value, OdooError> {
    let instance_for_hint = instance_from_args(&args, &tool.op);
    let result = call_tool_inner(pool, tool, args).await;
    match (result, instance_for_hint) {
        (Err(error), Some(instance)) => Err(add_field_hint(pool, &instance, error).await),
        (result, _) => result,
    }
}

async fn call_tool_inner(
    pool: &OdooClientPool,
    tool: &ToolDef,
    args: Value,
) -> Result<Value, OdooError> {
    let requested_instance = instance_from_args(&args, &tool.op);
    if controlled_mode()
        && is_mutating_op(&tool.op.op_type)
        && tool.op.op_type != "execute_capability"
    {
        audit_tool_denial(
            requested_instance.as_deref().unwrap_or("unknown"),
            tool,
            "controlled_mode",
            "",
        );
        return Err(OdooError::InvalidResponse(
            "generic mutation tools are disabled in controlled capability mode".into(),
        ));
    }
    let args = if let Some(instance) = requested_instance {
        let canonical_instance = pool
            .resolve_instance_name(&instance)
            .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
        let disabled_packs = pool.disabled_packs(&canonical_instance);
        let snapshot = if tool.required_modules.is_empty() {
            None
        } else {
            Some(pool.module_snapshot(&canonical_instance).await)
        };
        if let Some((reason, detail)) = capability_denial(tool, snapshot.as_ref(), &disabled_packs)
        {
            audit_tool_denial(&canonical_instance, tool, reason, &detail);
            return Err(OdooError::InvalidResponse(format!(
                "Tool '{}' is unavailable for instance '{}': {} ({})",
                tool.name, canonical_instance, reason, detail
            )));
        }
        pool.apply_instance_tool_config(&canonical_instance, tool, args)?
    } else {
        args
    };

    execute_op(pool, &tool.op, args).await
}

pub async fn execute_op(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    match op.op_type.as_str() {
        "search" => op_search(pool, op, args).await,
        "search_read" => op_search_read(pool, op, args).await,
        "read" => op_read(pool, op, args).await,
        "create" => op_create(pool, op, args).await,
        "write" => op_write(pool, op, args).await,
        "unlink" => op_unlink(pool, op, args).await,
        "search_count" => op_search_count(pool, op, args).await,
        "workflow_action" => op_workflow_action(pool, op, args).await,
        "execute" => op_execute(pool, op, args).await,
        "generate_report" => op_generate_report(pool, op, args).await,
        "get_model_metadata" => op_get_model_metadata(pool, op, args).await,
        "database_cleanup" => op_database_cleanup(pool, op, args).await,
        "deep_cleanup" => op_deep_cleanup(pool, op, args).await,
        "stock_inventory_reversal_cleanup" => {
            op_stock_inventory_reversal_cleanup(pool, op, args).await
        }
        "read_group" => op_read_group(pool, op, args).await,
        "name_search" => op_name_search(pool, op, args).await,
        "name_get" => op_name_get(pool, op, args).await,
        "default_get" => op_default_get(pool, op, args).await,
        "copy" => op_copy(pool, op, args).await,
        "onchange" => op_onchange(pool, op, args).await,
        "list_models" => op_list_models(pool, op, args).await,
        "list_instances" => Ok(ok_text(json!({ "instances": pool.instance_summaries() }))),
        "check_access" => op_check_access(pool, op, args).await,
        "access_rules" => op_access_rules(pool, op, args).await,
        "model_schema" => op_model_schema(pool, op, args).await,
        "web_search_read" => op_web_search_read(pool, op, args).await,
        "create_batch" => op_create_batch(pool, op, args).await,
        "execute_capability" => capability::execute(pool, args).await.map(ok_text),
        "refresh_capabilities" => op_refresh_capabilities(pool, op, args).await,
        other => Err(OdooError::InvalidResponse(format!(
            "Unknown op.type: {other}"
        ))),
    }
}

async fn op_refresh_capabilities(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let snapshot = pool.refresh_module_snapshot(&instance).await?;
    Ok(ok_text(serde_json::to_value(snapshot).map_err(
        |error| OdooError::InvalidResponse(error.to_string()),
    )?))
}

fn controlled_mode() -> bool {
    std::env::var("ODOO_CAPABILITY_CONTROLLED_MODE").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "y" | "on"
        )
    })
}

fn ptr<'a>(args: &'a Value, op: &'a OpSpec, key: &str) -> Option<&'a Value> {
    op.map.get(key).and_then(|p| args.pointer(p))
}

/// Appends `. Did you mean: ...?` to an Odoo "invalid field" error, using the model's field names.
/// The original error is returned unchanged when the message has another shape or no name is close.
async fn add_field_hint(pool: &OdooClientPool, instance: &str, error: OdooError) -> OdooError {
    let OdooError::Api {
        status,
        message,
        body,
    } = &error
    else {
        return error;
    };
    let Some((model, bad_field)) = parse_invalid_field(message) else {
        return error;
    };
    let Ok(metadata) = fetch_model_metadata_cached(pool, instance, model, None).await else {
        return error;
    };
    let names: Vec<String> = metadata
        .pointer("/model/fields")
        .and_then(Value::as_object)
        .map(|fields| fields.keys().cloned().collect())
        .unwrap_or_default();
    let suggestions = closest_field_names(&bad_field, &names, 5);
    if suggestions.is_empty() {
        return error;
    }
    OdooError::Api {
        status: *status,
        message: format!("{message}. Did you mean: {}?", suggestions.join(", ")),
        body: body.clone(),
    }
}

/// Reads metadata through the cache so a hint does not repeat fields_get.
/// A non-empty context bypasses the cache because labels depend on its language.
async fn fetch_model_metadata_cached(
    pool: &OdooClientPool,
    instance: &str,
    model: &str,
    context: Option<Value>,
) -> Result<Value, OdooError> {
    let use_cache = context.as_ref().is_none_or(is_empty_context);
    let cache_ttl_secs: u64 = std::env::var("ODOO_METADATA_CACHE_TTL_SECS")
        .unwrap_or_else(|_| "300".to_string())
        .parse()
        .unwrap_or(300);
    if !use_cache || cache_ttl_secs == 0 {
        return fetch_model_metadata(pool, instance, model, context).await;
    }
    if let Some(cached) = pool.metadata_cache.get(instance, model).await {
        return Ok(cached);
    }
    let metadata = fetch_model_metadata(pool, instance, model, None).await?;
    pool.metadata_cache
        .insert(instance, model, metadata.clone(), cache_ttl_secs)
        .await;
    Ok(metadata)
}

/// Parses the three Odoo invalid-field shapes. Returns (model named in the error, field name).
fn parse_invalid_field(message: &str) -> Option<(&str, String)> {
    // Invalid field 'x' on model 'm'  |  Invalid field 'x' on 'm'
    if let Some(rest) = message.strip_prefix("Invalid field '") {
        let (field, after) = rest.split_once('\'')?;
        let after = after.strip_prefix(" on ")?;
        let after = after.strip_prefix("model ").unwrap_or(after);
        let model = after.strip_prefix('\'')?.split('\'').next()?;
        return Some((model, field.to_string()));
    }
    // Invalid field m.x in leaf (...)
    let rest = message.strip_prefix("Invalid field ")?;
    let path = rest.split(" in leaf").next()?;
    let (model, field) = path.rsplit_once('.')?;
    if model.is_empty() || field.is_empty() || path.contains(' ') {
        return None;
    }
    Some((model, field.to_string()))
}

/// Up to `limit` field names similar to `wanted`, best first.
/// Similarity: shared word parts (split on `_`, ignoring the generic parts `id`, `ids`, `is`),
/// then edit distance, which must be at most a third of the longer name.
fn closest_field_names(wanted: &str, names: &[String], limit: usize) -> Vec<String> {
    let wanted_parts = significant_parts(wanted);
    let mut scored: Vec<(usize, usize, &String)> = names
        .iter()
        .filter(|name| name.as_str() != wanted)
        .filter_map(|name| {
            let shared = wanted_parts.intersection(&significant_parts(name)).count();
            let distance = edit_distance(wanted, name);
            let max_distance = wanted.len().max(name.len()) / 3;
            (shared > 0 || distance <= max_distance).then_some((shared, distance, name))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, name)| name.clone())
        .collect()
}

/// Word parts of a field name that identify it: generic `id`/`ids`/`is` are ignored.
fn significant_parts(name: &str) -> BTreeSet<&str> {
    name.split('_')
        .filter(|p| !p.is_empty() && !matches!(*p, "id" | "ids" | "is"))
        .collect()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

fn instance_from_args(args: &Value, op: &OpSpec) -> Option<String> {
    ptr(args, op, "instance")
        .and_then(|value| value.as_str())
        .map(|value| value.to_string())
}

fn resolve_instance_name_from_env(env: &OdooEnvConfig, requested: &str) -> anyhow::Result<String> {
    if env.instances.contains_key(requested) {
        return Ok(requested.to_string());
    }

    let requested_folded = requested.trim().to_ascii_lowercase();
    if let Some((canonical_name, _)) = env
        .instances
        .iter()
        .find(|(name, _)| name.to_ascii_lowercase() == requested_folded)
    {
        return Ok(canonical_name.clone());
    }

    let available = env.instances.keys().cloned().collect::<Vec<_>>().join(", ");
    if let Some(suggestion) = suggest_instance_name(env, requested) {
        anyhow::bail!(
            "Unknown Odoo instance '{requested}'. Did you mean '{suggestion}'? Available: {available}"
        );
    }

    anyhow::bail!("Unknown Odoo instance '{requested}'. Available: {available}");
}

fn suggest_instance_name(env: &OdooEnvConfig, requested: &str) -> Option<String> {
    let requested_folded = fold_instance_lookup_key(requested);
    if requested_folded.is_empty() {
        return None;
    }

    let mut matches = env
        .instances
        .iter()
        .filter(|(canonical_name, _)| fold_instance_lookup_key(canonical_name) == requested_folded)
        .map(|(canonical_name, _)| canonical_name.clone())
        .collect::<Vec<_>>();

    matches.sort();
    matches.dedup();
    if matches.len() == 1 {
        return matches.into_iter().next();
    }

    None
}

fn fold_instance_lookup_key(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

fn deep_merge_values(base: Value, overlay: Value) -> Value {
    match (base, overlay) {
        (Value::Object(mut base_map), Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.remove(&key) {
                    Some(existing) => {
                        base_map.insert(key, deep_merge_values(existing, value));
                    }
                    None => {
                        base_map.insert(key, value);
                    }
                }
            }
            Value::Object(base_map)
        }
        (_, overlay) => overlay,
    }
}

/// Records returned by `odoo_search_read` when the caller gives no `limit`.
const DEFAULT_SEARCH_READ_LIMIT: i64 = 80;

fn req_str(args: &Value, op: &OpSpec, key: &str) -> Result<String, OdooError> {
    let v = ptr(args, op, key).ok_or_else(|| {
        OdooError::InvalidResponse(format!("Missing required argument '{key}' (map)"))
    })?;
    v.as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| OdooError::InvalidResponse(format!("Argument '{key}' must be string")))
}

fn opt_str(args: &Value, op: &OpSpec, key: &str) -> Result<Option<String>, OdooError> {
    match ptr(args, op, key) {
        None => Ok(None),
        Some(v) if v.is_null() => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| OdooError::InvalidResponse(format!("Argument '{key}' must be string"))),
    }
}

fn opt_i64(args: &Value, op: &OpSpec, key: &str) -> Result<Option<i64>, OdooError> {
    match ptr(args, op, key) {
        None => Ok(None),
        Some(v) if v.is_null() => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| OdooError::InvalidResponse(format!("Argument '{key}' must be integer"))),
    }
}

fn opt_bool(args: &Value, op: &OpSpec, key: &str) -> Result<Option<bool>, OdooError> {
    match ptr(args, op, key) {
        None => Ok(None),
        Some(v) if v.is_null() => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| OdooError::InvalidResponse(format!("Argument '{key}' must be boolean"))),
    }
}

fn opt_value(args: &Value, op: &OpSpec, key: &str) -> Option<Value> {
    ptr(args, op, key).cloned().filter(|v| !v.is_null())
}

fn req_value(args: &Value, op: &OpSpec, key: &str) -> Result<Value, OdooError> {
    ptr(args, op, key).cloned().ok_or_else(|| {
        OdooError::InvalidResponse(format!("Missing required argument '{key}' (map)"))
    })
}

fn opt_vec_string(args: &Value, op: &OpSpec, key: &str) -> Result<Option<Vec<String>>, OdooError> {
    let Some(v) = ptr(args, op, key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let arr = v
        .as_array()
        .ok_or_else(|| OdooError::InvalidResponse(format!("Argument '{key}' must be array")))?;
    let mut out = Vec::new();
    for x in arr {
        let s = x.as_str().ok_or_else(|| {
            OdooError::InvalidResponse(format!("Argument '{key}' items must be string"))
        })?;
        out.push(s.to_string());
    }
    Ok(Some(out))
}

fn opt_vec_i64(args: &Value, op: &OpSpec, key: &str) -> Result<Option<Vec<i64>>, OdooError> {
    let Some(v) = ptr(args, op, key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let arr = v
        .as_array()
        .ok_or_else(|| OdooError::InvalidResponse(format!("Argument '{key}' must be array")))?;
    let mut out = Vec::new();
    for x in arr {
        let n = x.as_i64().ok_or_else(|| {
            OdooError::InvalidResponse(format!("Argument '{key}' items must be integer"))
        })?;
        out.push(n);
    }
    Ok(Some(out))
}

fn req_vec_i64(args: &Value, op: &OpSpec, key: &str) -> Result<Vec<i64>, OdooError> {
    let v = ptr(args, op, key).ok_or_else(|| {
        OdooError::InvalidResponse(format!("Missing required argument '{key}' (map)"))
    })?;
    let arr = v
        .as_array()
        .ok_or_else(|| OdooError::InvalidResponse(format!("Argument '{key}' must be array")))?;
    let mut out = Vec::new();
    for x in arr {
        let n = x.as_i64().ok_or_else(|| {
            OdooError::InvalidResponse(format!("Argument '{key}' items must be integer"))
        })?;
        out.push(n);
    }
    Ok(out)
}

fn ok_text(payload: Value) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        }]
    })
}

async fn op_search(pool: &OdooClientPool, op: &OpSpec, args: Value) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

    let domain = opt_value(&args, op, "domain");
    let limit = opt_i64(&args, op, "limit")?;
    let offset = opt_i64(&args, op, "offset")?;
    let order = opt_str(&args, op, "order")?;
    let context = opt_value(&args, op, "context");

    let ids = client
        .search(&model, domain, limit, offset, order, context)
        .await?;
    Ok(ok_text(json!({ "ids": ids, "count": ids.len() })))
}

async fn op_search_read(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

    let domain = opt_value(&args, op, "domain");
    let fields = opt_vec_string(&args, op, "fields")?;
    let limit = opt_i64(&args, op, "limit")?;
    let offset = opt_i64(&args, op, "offset")?;
    let order = opt_str(&args, op, "order")?;
    let context = opt_value(&args, op, "context");
    let version = pool.odoo_version(&instance).await;
    let (fields, datas) = attachment_read_fields(version, &model, fields);

    // Without an explicit limit, fetch one extra record to learn whether more exist.
    let page_limit = match limit {
        Some(_) => limit,
        None => Some(DEFAULT_SEARCH_READ_LIMIT + 1),
    };
    let mut records = client
        .search_read(&model, domain, fields, page_limit, offset, order, context)
        .await?;
    let has_more = limit.is_none()
        && records
            .as_array()
            .is_some_and(|a| a.len() > DEFAULT_SEARCH_READ_LIMIT as usize);
    if has_more && let Some(items) = records.as_array_mut() {
        items.truncate(DEFAULT_SEARCH_READ_LIMIT as usize);
    }
    let records = normalize_read(&client, version, &model, records, datas).await?;
    let count = records.as_array().map(|a| a.len()).unwrap_or(0);
    if limit.is_some() {
        return Ok(ok_text(json!({ "records": records, "count": count })));
    }
    let mut payload = json!({ "records": records, "count": count, "has_more": has_more });
    if has_more {
        payload["note"] = json!(format!(
            "Only the first {DEFAULT_SEARCH_READ_LIMIT} records are returned. Pass limit and offset to page through the rest."
        ));
    }
    Ok(ok_text(payload))
}

async fn op_read(pool: &OdooClientPool, op: &OpSpec, args: Value) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let ids = req_vec_i64(&args, op, "ids")?;
    let fields = opt_vec_string(&args, op, "fields")?;
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let version = pool.odoo_version(&instance).await;
    let (fields, datas) = attachment_read_fields(version, &model, fields);
    let records = client.read(&model, ids, fields, context).await?;
    let records = normalize_read(&client, version, &model, records, datas).await?;
    Ok(ok_text(json!({ "records": records })))
}

async fn op_create(pool: &OdooClientPool, op: &OpSpec, args: Value) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let values = req_value(&args, op, "values")?;
    let context = opt_value(&args, op, "context");
    let values = attachment_write_values(pool.odoo_version(&instance).await, &model, values);

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let id = client.create(&model, values, context).await?;
    Ok(ok_text(json!({ "id": id, "success": true })))
}

async fn op_write(pool: &OdooClientPool, op: &OpSpec, args: Value) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let ids = req_vec_i64(&args, op, "ids")?;
    let values = req_value(&args, op, "values")?;
    let context = opt_value(&args, op, "context");
    let values = attachment_write_values(pool.odoo_version(&instance).await, &model, values);

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let ok = client.write(&model, ids.clone(), values, context).await?;
    Ok(ok_text(
        json!({ "success": ok, "updated_count": ids.len() }),
    ))
}

/// Odoo 20 removed ir.attachment.datas (writes are silently dropped); raw takes the same base64 string.
fn attachment_write_values(version: OdooVersion, model: &str, values: Value) -> Value {
    if model != "ir.attachment" || !version.at_least(20, 0) {
        return values;
    }
    rename_keys(values, "datas", "raw")
}

/// On Odoo 20 a read of ir.attachment.datas becomes raw, renamed back afterwards.
fn attachment_read_fields(
    version: OdooVersion,
    model: &str,
    fields: Option<Vec<String>>,
) -> (Option<Vec<String>>, bool) {
    match fields {
        Some(fields)
            if model == "ir.attachment"
                && version.at_least(20, 0)
                && fields.iter().any(|f| f == "datas") =>
        {
            let fields = fields
                .into_iter()
                .map(|f| if f == "datas" { "raw".to_string() } else { f })
                .collect();
            (Some(fields), true)
        }
        fields => (fields, false),
    }
}

fn rename_keys(value: Value, from: &str, to: &str) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| rename_keys(item, from, to))
                .collect(),
        ),
        Value::Object(mut map) => {
            if let Some(v) = map.remove(from) {
                map.insert(to.to_string(), v);
            }
            Value::Object(map)
        }
        other => other,
    }
}

/// Odoo 20 reads binary fields as {content, size, filename}; flatten to the base64 string
/// every older version returns. Only fields typed binary are touched, never Json fields.
async fn normalize_read(
    client: &OdooClient,
    version: OdooVersion,
    model: &str,
    records: Value,
    datas_requested: bool,
) -> Result<Value, OdooError> {
    if !version.at_least(20, 0) {
        return Ok(records);
    }
    let records = flatten_binary_fields(client, model, records).await?;
    Ok(if datas_requested {
        rename_keys(records, "raw", "datas")
    } else {
        records
    })
}

async fn flatten_binary_fields(
    client: &OdooClient,
    model: &str,
    records: Value,
) -> Result<Value, OdooError> {
    let candidates: BTreeSet<String> = records
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .flat_map(|record| record.iter())
        .filter(|(_, v)| v.get("content").is_some_and(Value::is_string))
        .map(|(k, _)| k.clone())
        .collect();
    if candidates.is_empty() {
        return Ok(records);
    }
    let fields = client.fields_get(model, None).await?;
    let binary: BTreeSet<&String> = candidates
        .iter()
        .filter(|name| fields.pointer(&format!("/{name}/type")) == Some(&json!("binary")))
        .collect();
    Ok(flatten_binary(records, &binary))
}

fn flatten_binary(records: Value, binary: &BTreeSet<&String>) -> Value {
    let Value::Array(items) = records else {
        return records;
    };
    Value::Array(
        items
            .into_iter()
            .map(|mut record| {
                if let Some(map) = record.as_object_mut() {
                    for (key, value) in map.iter_mut() {
                        if binary.contains(key)
                            && let Some(content) = value.get("content").cloned()
                        {
                            *value = content;
                        }
                    }
                }
                record
            })
            .collect(),
    )
}

async fn op_unlink(pool: &OdooClientPool, op: &OpSpec, args: Value) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let ids = req_vec_i64(&args, op, "ids")?;
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let ok = client.unlink(&model, ids.clone(), context).await?;
    Ok(ok_text(
        json!({ "success": ok, "deleted_count": ids.len() }),
    ))
}

async fn op_search_count(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let domain = opt_value(&args, op, "domain");
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let count = client.search_count(&model, domain, context).await?;
    Ok(ok_text(json!({ "count": count })))
}

/// Built-in workflow actions that `odoo_workflow_action` may run without a
/// per-instance `executeAllowlist` entry. `odoo_execute` does not use this table.
const BUILTIN_WORKFLOW_ACTIONS: &[(&str, &[&str])] = &[
    (
        "sale.order",
        &[
            "action_confirm",
            "action_cancel",
            "action_draft",
            "action_lock",
            "action_unlock",
        ],
    ),
    (
        "purchase.order",
        &["button_confirm", "button_cancel", "button_draft"],
    ),
    (
        "account.move",
        &["action_post", "button_draft", "button_cancel"],
    ),
    (
        "stock.picking",
        &[
            "action_confirm",
            "action_assign",
            "button_validate",
            "action_cancel",
        ],
    ),
    ("sale.advance.payment.inv", &["create_invoices"]),
];

fn workflow_action_allowed(
    pool: &OdooClientPool,
    instance: &str,
    model: &str,
    action: &str,
) -> bool {
    BUILTIN_WORKFLOW_ACTIONS
        .iter()
        .any(|(m, actions)| *m == model && actions.contains(&action))
        || pool.execute_allowed(instance, model, action)
}

async fn op_workflow_action(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let ids = req_vec_i64(&args, op, "ids")?;
    let action = req_str(&args, op, "action")?;
    let context = opt_value(&args, op, "context");

    if !workflow_action_allowed(pool, &instance, &model, &action) {
        return Err(OdooError::InvalidResponse(format!(
            "Action '{action}' on model '{model}' is not allowed for instance '{instance}': \
             not a built-in workflow action and not in toolConfig.executeAllowlist"
        )));
    }

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let params = Map::new();
    let result = client
        .call_named(&model, &action, Some(ids.clone()), params, context)
        .await?;
    Ok(ok_text(json!({ "result": result, "executed_on": ids })))
}

async fn op_execute(pool: &OdooClientPool, op: &OpSpec, args: Value) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let method = req_str(&args, op, "method")?;
    if !pool.execute_allowed(&instance, &model, &method) {
        return Err(OdooError::InvalidResponse(format!(
            "Method '{method}' on model '{model}' is not allowlisted for instance '{instance}'"
        )));
    }
    let args_val = ptr(&args, op, "args").cloned().unwrap_or(Value::Null);
    let kwargs_val = ptr(&args, op, "kwargs").cloned().unwrap_or(Value::Null);
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

    let mut params = Map::new();
    let mut ids: Option<Vec<i64>> = None;

    if !args_val.is_null() {
        match args_val {
            Value::Array(arr) => {
                if arr.len() == 1 {
                    if let Some(Value::Array(inner)) = arr.first() {
                        let maybe_ids: Option<Vec<i64>> =
                            inner.iter().map(|x| x.as_i64()).collect::<Option<Vec<_>>>();
                        if maybe_ids.is_some() {
                            ids = maybe_ids;
                        } else {
                            params.insert("args".to_string(), Value::Array(arr));
                        }
                    } else {
                        params.insert("args".to_string(), Value::Array(arr));
                    }
                } else {
                    params.insert("args".to_string(), Value::Array(arr));
                }
            }
            Value::Object(map) => {
                for (k, v) in map {
                    params.insert(k, v);
                }
            }
            other => {
                params.insert("arg".to_string(), other);
            }
        }
    }

    if let Value::Object(map) = kwargs_val {
        for (k, v) in map {
            params.insert(k, v);
        }
    } else if !kwargs_val.is_null() {
        params.insert("kwargs".to_string(), kwargs_val);
    }

    let result = client
        .call_named(&model, &method, ids, params, context)
        .await?;
    Ok(ok_text(json!({ "result": result })))
}

fn is_mutating_op(op_type: &str) -> bool {
    matches!(
        op_type,
        "create"
            | "write"
            | "unlink"
            | "workflow_action"
            | "execute"
            | "database_cleanup"
            | "deep_cleanup"
            | "stock_inventory_reversal_cleanup"
            | "copy"
            | "create_batch"
            | "execute_capability"
    )
}

async fn op_generate_report(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let report_name = req_str(&args, op, "reportName")?;
    let ids = req_vec_i64(&args, op, "ids")?;
    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

    let pdf_bytes = client.download_report_pdf(&report_name, &ids).await?;
    enforce_report_size(pdf_bytes.len(), max_report_bytes()?)?;
    let pdf_base64 = base64::engine::general_purpose::STANDARD.encode(pdf_bytes);
    Ok(ok_text(json!({
        "pdf_base64": pdf_base64,
        "report_name": report_name,
        "record_ids": ids
    })))
}

async fn op_get_model_metadata(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let context = opt_value(&args, op, "context");
    let requested = opt_vec_string(&args, op, "fields")?;
    let full = fetch_model_metadata_cached(pool, &instance, &model, context).await?;

    let Some(names) = requested else {
        return Ok(ok_text(full));
    };
    let all_fields = full
        .pointer("/model/fields")
        .cloned()
        .unwrap_or(Value::Null);
    let mut selected = serde_json::Map::new();
    let mut unknown = Vec::new();
    for name in names {
        match all_fields.get(&name) {
            Some(definition) => {
                selected.insert(name, definition.clone());
            }
            None => unknown.push(name),
        }
    }
    let mut result = full;
    result["model"]["fields"] = Value::Object(selected);
    result["unknownFields"] = json!(unknown);
    Ok(ok_text(result))
}

fn is_empty_context(context: &Value) -> bool {
    context.as_object().is_none_or(serde_json::Map::is_empty)
}

/// Builds the full metadata document for a model: fields_get plus the model's label.
async fn fetch_model_metadata(
    pool: &OdooClientPool,
    instance: &str,
    model: &str,
    context: Option<Value>,
) -> Result<Value, OdooError> {
    let client = pool
        .get(instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let fields = client.fields_get(model, context.clone()).await?;

    let domain = json!([["model", "=", model]]);
    let info = client
        .search_read(
            "ir.model",
            Some(domain),
            Some(vec!["name".to_string(), "model".to_string()]),
            Some(1),
            None,
            None,
            context,
        )
        .await?;

    let description = info
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|o| o.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or(model)
        .to_string();

    Ok(json!({
        "model": {
            "name": model,
            "description": description,
            "fields": fields
        }
    }))
}

async fn op_database_cleanup(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let report = cleanup::database::execute_full_cleanup(
        &client,
        cleanup::database::CleanupOptions {
            remove_test_data: opt_bool(&args, op, "removeTestData")?,
            remove_inactive_records: opt_bool(&args, op, "removeInactivRecords")?,
            cleanup_drafts: opt_bool(&args, op, "cleanupDrafts")?,
            archive_old_records: opt_bool(&args, op, "archiveOldRecords")?,
            optimize_database: opt_bool(&args, op, "optimizeDatabase")?,
            days_threshold: opt_i64(&args, op, "daysThreshold")?,
            dry_run: Some(opt_bool(&args, op, "dryRun")?.unwrap_or(true)),
        },
    )
    .await?;
    let v = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
    Ok(ok_text(v))
}

async fn op_deep_cleanup(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let report = cleanup::deep::execute_deep_cleanup(
        &client,
        cleanup::deep::DeepCleanupOptions {
            dry_run: Some(opt_bool(&args, op, "dryRun")?.unwrap_or(true)),
            keep_company_defaults: opt_bool(&args, op, "keepCompanyDefaults")?,
            keep_user_accounts: opt_bool(&args, op, "keepUserAccounts")?,
            keep_menus: opt_bool(&args, op, "keepMenus")?,
            keep_groups: opt_bool(&args, op, "keepGroups")?,
        },
    )
    .await?;
    let v = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
    Ok(ok_text(v))
}

async fn op_stock_inventory_reversal_cleanup(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let lines = req_value(&args, op, "lines")?;
    let lines = serde_json::from_value(lines).map_err(|e| {
        OdooError::InvalidResponse(format!(
            "Argument 'lines' must be an array of stock inventory reversal lines: {e}"
        ))
    })?;
    let report = cleanup::stock_inventory::execute_stock_inventory_reversal(
        &client,
        cleanup::stock_inventory::InventoryReversalOptions {
            lines,
            dry_run: Some(opt_bool(&args, op, "dryRun")?.unwrap_or(true)),
            confirm: Some(opt_bool(&args, op, "confirm")?.unwrap_or(false)),
            allow_negative: Some(opt_bool(&args, op, "allowNegative")?.unwrap_or(false)),
            reference: opt_str(&args, op, "reference")?,
        },
    )
    .await?;
    let v = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
    Ok(ok_text(v))
}

async fn op_read_group(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let domain = opt_value(&args, op, "domain").unwrap_or_else(|| json!([]));
    let groupby = opt_vec_string(&args, op, "groupby")?.unwrap_or_default();
    let mut aggregates = opt_vec_string(&args, op, "aggregates")?.unwrap_or_default();
    let having = opt_value(&args, op, "having");
    let offset = opt_i64(&args, op, "offset")?;
    let limit = opt_i64(&args, op, "limit")?;
    let mut order = opt_str(&args, op, "order")?;
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

    // shortcut: pre-0.7 input (fields/lazy/orderby) is still mapped; drop this block in 0.8.
    let legacy_fields = opt_vec_string(&args, op, "fields")?;
    let legacy_input = legacy_fields.is_some()
        || ptr(&args, op, "lazy").is_some()
        || ptr(&args, op, "orderby").is_some();
    let mut deprecation = None;
    if legacy_input {
        order = order.or(opt_str(&args, op, "orderby")?);
        let fields = legacy_fields.unwrap_or_default();
        let plain: Vec<&String> = fields
            .iter()
            .filter(|f| !f.contains(':') && !groupby.contains(f))
            .collect();
        let field_meta = if plain.is_empty() {
            json!({})
        } else {
            let mut params = Map::new();
            params.insert("attributes".into(), json!(["aggregator", "group_operator"]));
            client
                .call_named(&model, "fields_get", None, params, context.clone())
                .await?
        };
        // Old read_group always returned a count per group.
        aggregates.push("__count".to_string());
        aggregates.extend(legacy_fields_to_aggregates(&fields, &groupby, &field_meta));
        deprecation = Some(
            "fields/lazy/orderby are deprecated: use aggregates (\"field:agg\") and order. \
             lazy is ignored; results are always grouped by every groupby entry."
                .to_string(),
        );
    }

    let groups = if pool.odoo_version(&instance).await.at_least(19, 0) {
        let mut params = Map::new();
        params.insert("domain".into(), domain);
        params.insert("groupby".into(), json!(groupby));
        params.insert("aggregates".into(), json!(aggregates));
        if let Some(having) = having {
            params.insert("having".into(), having);
        }
        insert_opt(&mut params, "offset", offset);
        insert_opt(&mut params, "limit", limit);
        insert_opt(&mut params, "order", order);
        client
            .call_named(&model, "formatted_read_group", None, params, context)
            .await?
    } else {
        if having.is_some() {
            return Err(OdooError::InvalidResponse(
                "'having' needs Odoo 19 or later".to_string(),
            ));
        }
        let mut params = Map::new();
        params.insert("domain".into(), domain);
        params.insert(
            "fields".into(),
            json!(aggregates_to_legacy_fields(&aggregates)),
        );
        params.insert("groupby".into(), json!(groupby));
        params.insert("lazy".into(), json!(false));
        insert_opt(&mut params, "offset", offset);
        insert_opt(&mut params, "limit", limit);
        // Old read_group sorts by the alias, not by "field:agg".
        let order = order.map(|o| {
            aggregates
                .iter()
                .fold(o, |o, a| o.replace(a.as_str(), &legacy_alias(a)))
        });
        insert_opt(&mut params, "orderby", order);
        let groups = client
            .call_named(&model, "read_group", None, params, context)
            .await?;
        rename_legacy_groups(groups, &aggregates)
    };
    let mut out = json!({ "groups": groups });
    if let Some(note) = deprecation {
        out["deprecation"] = json!(note);
    }
    Ok(ok_text(out))
}

fn insert_opt<T: serde::Serialize>(params: &mut Map<String, Value>, key: &str, value: Option<T>) {
    if let Some(value) = value {
        params.insert(key.into(), json!(value));
    }
}

/// Old `fields` -> new `aggregates`: "x:sum" and "a:sum(x)" become "x:sum"; plain
/// names use the field's own aggregator from fields_get, or are dropped without one.
fn legacy_fields_to_aggregates(fields: &[String], groupby: &[String], meta: &Value) -> Vec<String> {
    fields
        .iter()
        .filter(|f| !groupby.contains(f))
        .filter_map(|f| match f.split_once(':') {
            Some((_, spec)) if spec.contains('(') => {
                let (agg, field) = spec.trim_end_matches(')').split_once('(')?;
                Some(format!("{field}:{agg}"))
            }
            Some(_) => Some(f.clone()),
            None => {
                let attrs = meta.get(f)?;
                let agg = attrs
                    .get("aggregator")
                    .or_else(|| attrs.get("group_operator"))
                    .and_then(Value::as_str)?;
                Some(format!("{f}:{agg}"))
            }
        })
        .collect()
}

/// Pre-19 read_group takes "alias:agg(field)"; "__count" comes back on its own when lazy=false.
fn aggregates_to_legacy_fields(aggregates: &[String]) -> Vec<String> {
    aggregates
        .iter()
        .filter(|a| a.as_str() != "__count")
        .filter_map(|a| {
            let (field, agg) = a.split_once(':')?;
            Some(format!("{}:{agg}({field})", legacy_alias(a)))
        })
        .collect()
}

fn legacy_alias(aggregate: &str) -> String {
    aggregate.replace(':', "__")
}

/// Renames pre-19 alias keys back to their "field:agg" spec so every version returns one shape.
fn rename_legacy_groups(groups: Value, aggregates: &[String]) -> Value {
    let Value::Array(groups) = groups else {
        return groups;
    };
    Value::Array(
        groups
            .into_iter()
            .map(|mut group| {
                if let Some(obj) = group.as_object_mut() {
                    for aggregate in aggregates {
                        if let Some(value) = obj.remove(&legacy_alias(aggregate)) {
                            obj.insert(aggregate.clone(), value);
                        }
                    }
                }
                group
            })
            .collect(),
    )
}

async fn op_name_search(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let name = opt_str(&args, op, "name")?;
    let domain = opt_value(&args, op, "args");
    let operator = opt_str(&args, op, "operator")?;
    let limit = opt_i64(&args, op, "limit")?;
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let result = client
        .name_search(&model, name, domain, operator, limit, context)
        .await?;
    Ok(ok_text(json!({ "results": result })))
}

async fn op_name_get(pool: &OdooClientPool, op: &OpSpec, args: Value) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let ids = req_vec_i64(&args, op, "ids")?;
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    // name_get was removed in Odoo 18; display_name is readable on every version.
    let records = client
        .read(&model, ids, Some(vec!["display_name".to_string()]), context)
        .await?;
    let names: Vec<Value> = records
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| json!([r["id"], r["display_name"]]))
        .collect();
    Ok(ok_text(json!({ "names": names })))
}

async fn op_default_get(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let fields_list = opt_vec_string(&args, op, "fields")?.unwrap_or_default();
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let result = client.default_get(&model, fields_list, context).await?;
    Ok(ok_text(json!({ "defaults": result })))
}

async fn op_copy(pool: &OdooClientPool, op: &OpSpec, args: Value) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let id = opt_i64(&args, op, "id")?
        .ok_or_else(|| OdooError::InvalidResponse("Missing required argument 'id'".to_string()))?;
    let default = opt_value(&args, op, "default");
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let new_id = client.copy(&model, id, default, context).await?;
    Ok(ok_text(json!({ "id": new_id, "success": true })))
}

async fn op_onchange(pool: &OdooClientPool, op: &OpSpec, args: Value) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let ids = req_vec_i64(&args, op, "ids")?;
    let values = req_value(&args, op, "values")?;
    let field_name = opt_vec_string(&args, op, "fieldName")?.unwrap_or_default();
    let mut field_onchange = opt_value(&args, op, "fieldOnchange").unwrap_or(json!({}));
    let context = opt_value(&args, op, "context");
    if pool.odoo_version(&instance).await.at_least(17, 0) {
        field_onchange = onchange_fields_spec(field_onchange);
    }

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let result = client
        .onchange(&model, ids, values, field_name, field_onchange, context)
        .await?;
    Ok(ok_text(json!({ "result": result })))
}

/// Odoo 17+ expects `fields_spec` ({"field": {}}); 16's `field_onchange` used {"field": "1"}.
fn onchange_fields_spec(spec: Value) -> Value {
    match spec {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, if v.is_object() { v } else { json!({}) }))
                .collect(),
        ),
        other => other,
    }
}

async fn op_list_models(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let domain =
        opt_value(&args, op, "domain").unwrap_or_else(|| json!([["transient", "=", false]]));
    let limit = opt_i64(&args, op, "limit")?;
    let offset = opt_i64(&args, op, "offset")?;
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

    let models = client
        .search_read(
            "ir.model",
            Some(domain),
            Some(vec!["model".to_string(), "name".to_string()]),
            limit,
            offset,
            None,
            context,
        )
        .await?;

    Ok(ok_text(json!({ "models": models })))
}

async fn op_access_rules(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let operation = opt_str(&args, op, "operation")?;
    if let Some(operation) = &operation
        && !["read", "write", "create", "unlink"].contains(&operation.as_str())
    {
        return Err(OdooError::InvalidResponse(format!(
            "operation must be read, write, create or unlink, got '{operation}'"
        )));
    }

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let context = Some(json!({ "active_test": false }));
    let fields = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect());
    let domain = |prefix: &str| {
        let mut domain = vec![json!(["model_id.model", "=", model])];
        if let Some(operation) = &operation {
            domain.push(json!([format!("{prefix}{operation}"), "=", true]));
        }
        Some(json!(domain))
    };

    // saas~19.4+ and 20 replace ir.model.access and ir.rule with ir.access.
    if cleanup::model_installed(&client, "ir.access").await? {
        let access = client
            .search_read(
                "ir.access",
                domain("for_"),
                fields(&[
                    "name",
                    "active",
                    "group_id",
                    "operation",
                    "domain",
                    "kind",
                    "for_read",
                    "for_write",
                    "for_create",
                    "for_unlink",
                ]),
                None,
                None,
                None,
                context,
            )
            .await?;
        return Ok(ok_text(
            json!({ "model": model, "source": "ir.access", "access": access }),
        ));
    }

    let access = client
        .search_read(
            "ir.model.access",
            domain("perm_"),
            fields(&[
                "name",
                "active",
                "group_id",
                "perm_read",
                "perm_write",
                "perm_create",
                "perm_unlink",
            ]),
            None,
            None,
            None,
            context.clone(),
        )
        .await?;
    let rules = client
        .search_read(
            "ir.rule",
            domain("perm_"),
            fields(&[
                "name",
                "active",
                "global",
                "groups",
                "domain_force",
                "perm_read",
                "perm_write",
                "perm_create",
                "perm_unlink",
            ]),
            None,
            None,
            None,
            context,
        )
        .await?;
    Ok(ok_text(json!({
        "model": model,
        "source": "ir.model.access+ir.rule",
        "access": access,
        "rules": rules,
    })))
}

async fn op_model_schema(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    Ok(ok_text(client.doc_model(&model).await?))
}

async fn op_web_search_read(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let mut params = Map::new();
    params.insert(
        "domain".into(),
        opt_value(&args, op, "domain").unwrap_or_else(|| json!([])),
    );
    params.insert(
        "specification".into(),
        req_value(&args, op, "specification")?,
    );
    insert_opt(&mut params, "offset", opt_i64(&args, op, "offset")?);
    insert_opt(&mut params, "limit", opt_i64(&args, op, "limit")?);
    insert_opt(&mut params, "order", opt_str(&args, op, "order")?);
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
    let result = client
        .call_named(&model, "web_search_read", None, params, context)
        .await?;
    Ok(ok_text(result))
}

async fn op_check_access(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let operation = req_str(&args, op, "operation")?;
    let ids = opt_vec_i64(&args, op, "ids")?;
    let context = opt_value(&args, op, "context");

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

    let mut params = Map::new();
    params.insert("operation".to_string(), json!(operation));
    // Legacy execute_kw needs ids as the first arg even for an empty recordset (model-level check).
    let record_ids = ids.clone().unwrap_or_default();

    let has_access = if pool.odoo_version(&instance).await.at_least(18, 0) {
        // has_access is public on 18+; check_access_rights/rule are gone from saas~19.1 and 20.
        client
            .call_named(&model, "has_access", Some(record_ids), params, context)
            .await?
            .as_bool()
            .unwrap_or(false)
    } else {
        let mut rights = params.clone();
        rights.insert("raise_exception".to_string(), json!(false));
        let model_ok = client
            .call_named(&model, "check_access_rights", None, rights, context.clone())
            .await?
            .as_bool()
            .unwrap_or(false);
        if model_ok && !record_ids.is_empty() {
            match client
                .call_named(
                    &model,
                    "check_access_rule",
                    Some(record_ids),
                    params,
                    context,
                )
                .await
            {
                Ok(_) => true,
                Err(OdooError::Api {
                    body: Some(ref body),
                    ..
                }) if body
                    .name
                    .as_deref()
                    .is_some_and(|n| n.contains("AccessError")) =>
                {
                    false
                }
                Err(error) => return Err(error),
            }
        } else {
            model_ok
        }
    };

    let result = json!({
        "has_access": has_access,
        "model": model,
        "operation": operation,
        "ids": ids,
    });

    Ok(ok_text(result))
}

async fn op_create_batch(
    pool: &OdooClientPool,
    op: &OpSpec,
    args: Value,
) -> Result<Value, OdooError> {
    let instance = req_str(&args, op, "instance")?;
    let model = req_str(&args, op, "model")?;
    let values_array = req_value(&args, op, "values")?;
    let context = opt_value(&args, op, "context");
    let values_array =
        attachment_write_values(pool.odoo_version(&instance).await, &model, values_array);

    // Validate values is an array
    let values_list = values_array
        .as_array()
        .ok_or_else(|| OdooError::InvalidResponse("'values' must be an array".to_string()))?;

    // Limit batch size to 100 to prevent abuse
    if values_list.len() > 100 {
        return Err(OdooError::InvalidResponse(
            "Batch size limited to 100 records".to_string(),
        ));
    }

    let client = pool
        .get(&instance)
        .await
        .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

    let mut created_ids = Vec::new();
    for values in values_list {
        let id = client
            .create(&model, values.clone(), context.clone())
            .await?;
        created_ids.push(id);
    }

    Ok(ok_text(json!({
        "ids": created_ids,
        "count": created_ids.len()
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn test_should_flatten_only_binary_typed_fields() {
        let records =
            json!([{"image": {"content": "QUJD", "size": 3}, "tax_totals": {"content": "x"}}]);
        let image = "image".to_string();
        let binary = BTreeSet::from([&image]);
        assert_eq!(
            flatten_binary(records, &binary),
            json!([{"image": "QUJD", "tax_totals": {"content": "x"}}])
        );
    }

    #[test]
    fn test_should_rewrite_attachment_datas_only_on_odoo20() {
        let v20 = OdooVersion {
            major: 20,
            minor: 0,
        };
        let v19 = OdooVersion {
            major: 19,
            minor: 0,
        };
        let values = json!({"name": "a.txt", "datas": "QUJD"});
        assert_eq!(
            attachment_write_values(v20, "ir.attachment", values.clone()),
            json!({"name": "a.txt", "raw": "QUJD"})
        );
        assert_eq!(
            attachment_write_values(v19, "ir.attachment", values.clone()),
            values
        );
        assert_eq!(
            attachment_write_values(v20, "res.partner", values.clone()),
            values
        );
        let (fields, renamed) = attachment_read_fields(
            v20,
            "ir.attachment",
            Some(vec!["datas".into(), "name".into()]),
        );
        assert!(renamed);
        assert_eq!(fields.unwrap(), ["raw", "name"]);
    }

    #[test]
    fn test_should_convert_field_onchange_to_fields_spec() {
        assert_eq!(
            onchange_fields_spec(json!({"partner_id": "1", "order_line": {"fields": {}}})),
            json!({"partner_id": {}, "order_line": {"fields": {}}})
        );
    }

    #[test]
    fn test_should_map_legacy_read_group_fields_to_aggregates() {
        let meta = json!({"amount_total": {"aggregator": "sum"}, "name": {}});
        let fields: Vec<String> = [
            "amount_total",
            "name",
            "state",
            "qty:max",
            "n:count_distinct(partner_id)",
        ]
        .map(String::from)
        .to_vec();
        let groupby = vec!["state".to_string()];
        assert_eq!(
            legacy_fields_to_aggregates(&fields, &groupby, &meta),
            ["amount_total:sum", "qty:max", "partner_id:count_distinct"]
        );
    }

    #[test]
    fn test_should_round_trip_aggregates_through_pre19_read_group() {
        let aggregates = vec!["amount_total:sum".to_string(), "__count".to_string()];
        assert_eq!(
            aggregates_to_legacy_fields(&aggregates),
            ["amount_total__sum:sum(amount_total)"]
        );
        let renamed = rename_legacy_groups(
            json!([{"state": "draft", "amount_total__sum": 10.0, "__count": 2}]),
            &aggregates,
        );
        assert_eq!(
            renamed,
            json!([{"state": "draft", "amount_total:sum": 10.0, "__count": 2}])
        );
    }
    use crate::odoo::config::{InstanceToolConfig, OdooEnvConfig, OdooInstanceConfig};
    use std::collections::HashMap;
    use std::sync::{Arc, RwLock};
    use tokio::sync::Mutex;

    #[test]
    fn parse_invalid_field_reads_all_three_odoo_shapes() {
        assert_eq!(
            parse_invalid_field("Invalid field 'group_ids' on model 'res.users'"),
            Some(("res.users", "group_ids".to_string()))
        );
        assert_eq!(
            parse_invalid_field("Invalid field 'input_cost' on 'mrp.bom'"),
            Some(("mrp.bom", "input_cost".to_string()))
        );
        assert_eq!(
            parse_invalid_field("Invalid field stock.move.product.name in leaf ('x', '=', 1)"),
            Some(("stock.move.product", "name".to_string()))
        );
        assert_eq!(parse_invalid_field("Access denied"), None);
    }

    #[test]
    fn closest_field_names_prefers_shared_parts_and_caps_results() {
        let names: Vec<String> = ["groups_id", "name", "login", "active", "cost_input"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(closest_field_names("group_ids", &names, 5)[0], "groups_id");
        assert_eq!(
            closest_field_names("input_cost", &names, 5)[0],
            "cost_input"
        );
        assert!(closest_field_names("zzzzzz", &names, 5).is_empty());
        assert!(closest_field_names("x", &names, 1).len() <= 1);
    }

    #[test]
    fn closest_field_names_rejects_loose_matches() {
        let type_names: Vec<String> = vec!["name".to_string()];
        assert!(closest_field_names("type", &type_names, 5).is_empty());
        let id_names: Vec<String> = vec!["partner_id".to_string()];
        assert!(closest_field_names("category_id", &id_names, 5).is_empty());
    }

    #[test]
    fn instance_summaries_omit_connection_secrets() {
        let pool = make_pool(None);
        {
            let mut env = pool.env.write().unwrap();
            let cfg = env.instances.get_mut("school-prod").unwrap();
            cfg.version = Some("19".into());
            cfg.tags = vec!["prod".into()];
            cfg.read_only = true;
        }
        let summaries = pool.instance_summaries();
        assert_eq!(summaries.len(), 1);
        assert_eq!(
            summaries[0],
            json!({"name": "school-prod", "version": "19", "readOnly": true, "tags": ["prod"]})
        );
        let text = summaries[0].to_string();
        for secret in ["localhost:8069", "\"school\"", "secret"] {
            assert!(!text.contains(secret), "leaked {secret}");
        }
    }

    fn make_pool(tool_config: Option<InstanceToolConfig>) -> OdooClientPool {
        let mut instances = HashMap::new();
        instances.insert(
            "school-prod".to_string(),
            OdooInstanceConfig {
                url: "http://localhost:8069".to_string(),
                db: Some("school".to_string()),
                api_key: Some("secret".to_string()),
                username: None,
                password: None,
                version: Some("19".to_string()),
                protocol: Default::default(),
                timeout_ms: None,
                max_retries: None,
                tool_config,
                read_only: false,
                tags: Vec::new(),
                aliases: Vec::new(),
                extra: HashMap::new(),
            },
        );

        OdooClientPool {
            env: Arc::new(RwLock::new(OdooEnvConfig { instances })),
            clients: Arc::new(Mutex::new(HashMap::new())),
            metadata_cache: MetadataCache::new(),
            module_snapshots: ModuleSnapshotStore::memory(),
        }
    }

    fn make_tool(name: &str, op_type: &str) -> ToolDef {
        ToolDef {
            name: name.to_string(),
            description: String::new(),
            pack: None,
            required_modules: Vec::new(),
            min_version: None,
            input_schema: json!({"type": "object"}),
            op: OpSpec {
                op_type: op_type.to_string(),
                map: HashMap::new(),
            },
            guards: None,
            enabled: true,
        }
    }

    #[test]
    fn report_size_limit_rejects_oversized_response() {
        assert!(enforce_report_size(10, 10).is_ok());
        assert!(enforce_report_size(11, 10).is_err());
    }

    fn make_op(map: HashMap<String, String>) -> OpSpec {
        OpSpec {
            op_type: "test".to_string(),
            map,
        }
    }

    #[test]
    fn test_resolve_instance_name_by_exact_canonical_name() {
        let pool = make_pool(None);

        let resolved = pool.resolve_instance_name("school-prod").unwrap();

        assert_eq!(resolved, "school-prod");
    }

    #[test]
    fn test_resolve_instance_name_by_case_insensitive_canonical_name() {
        let pool = make_pool(None);

        let resolved = pool.resolve_instance_name("SCHOOL-PROD").unwrap();

        assert_eq!(resolved, "school-prod");
    }

    #[test]
    fn test_resolve_instance_name_suggests_matching_canonical_name() {
        let pool = make_pool(None);

        let error = pool.resolve_instance_name("school prod").unwrap_err();

        assert!(error.to_string().contains("Did you mean 'school-prod'?"));
    }

    #[test]
    fn test_resolve_instance_name_rejects_legacy_alias_values() {
        let pool = make_pool(None);

        let error = pool.resolve_instance_name("school").unwrap_err();

        assert!(error.to_string().contains("Unknown Odoo instance 'school'"));
    }

    #[test]
    fn test_ptr_finds_value_by_json_pointer() {
        let args = json!({
            "data": {
                "name": "test"
            }
        });
        let mut map = HashMap::new();
        map.insert("key".to_string(), "/data/name".to_string());
        let op = make_op(map);

        let result = ptr(&args, &op, "key");
        assert_eq!(result, Some(&json!("test")));
    }

    #[test]
    fn test_ptr_returns_none_for_missing_key() {
        let args = json!({"data": "value"});
        let op = make_op(HashMap::new());

        let result = ptr(&args, &op, "nonexistent");
        assert!(result.is_none());
    }

    #[test]
    fn test_ptr_returns_none_for_invalid_pointer() {
        let args = json!({"data": "value"});
        let mut map = HashMap::new();
        map.insert("key".to_string(), "/nonexistent/path".to_string());
        let op = make_op(map);

        let result = ptr(&args, &op, "key");
        assert!(result.is_none());
    }

    #[test]
    fn test_req_str_success() {
        let args = json!({"name": "test"});
        let mut map = HashMap::new();
        map.insert("name".to_string(), "/name".to_string());
        let op = make_op(map);

        let result = req_str(&args, &op, "name").unwrap();
        assert_eq!(result, "test");
    }

    #[test]
    fn test_req_str_missing_returns_error() {
        let args = json!({});
        let op = make_op(HashMap::new());

        let result = req_str(&args, &op, "name");
        assert!(result.is_err());
    }

    #[test]
    fn test_req_str_non_string_returns_error() {
        let args = json!({"name": 123});
        let mut map = HashMap::new();
        map.insert("name".to_string(), "/name".to_string());
        let op = make_op(map);

        let result = req_str(&args, &op, "name");
        assert!(result.is_err());
    }

    #[test]
    fn test_opt_str_success() {
        let args = json!({"name": "test"});
        let mut map = HashMap::new();
        map.insert("name".to_string(), "/name".to_string());
        let op = make_op(map);

        let result = opt_str(&args, &op, "name").unwrap();
        assert_eq!(result, Some("test".to_string()));
    }

    #[test]
    fn test_opt_str_missing_returns_none() {
        let args = json!({});
        let op = make_op(HashMap::new());

        let result = opt_str(&args, &op, "name").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_opt_str_null_returns_none() {
        let args = json!({"name": null});
        let mut map = HashMap::new();
        map.insert("name".to_string(), "/name".to_string());
        let op = make_op(map);

        let result = opt_str(&args, &op, "name").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_opt_i64_success() {
        let args = json!({"count": 42});
        let mut map = HashMap::new();
        map.insert("count".to_string(), "/count".to_string());
        let op = make_op(map);

        let result = opt_i64(&args, &op, "count").unwrap();
        assert_eq!(result, Some(42));
    }

    #[test]
    fn test_opt_i64_missing_returns_none() {
        let args = json!({});
        let op = make_op(HashMap::new());

        let result = opt_i64(&args, &op, "count").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_opt_i64_null_returns_none() {
        let args = json!({"count": null});
        let mut map = HashMap::new();
        map.insert("count".to_string(), "/count".to_string());
        let op = make_op(map);

        let result = opt_i64(&args, &op, "count").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_opt_bool_success() {
        let args = json!({"active": true});
        let mut map = HashMap::new();
        map.insert("active".to_string(), "/active".to_string());
        let op = make_op(map);

        let result = opt_bool(&args, &op, "active").unwrap();
        assert_eq!(result, Some(true));
    }

    #[test]
    fn test_opt_bool_missing_returns_none() {
        let args = json!({});
        let op = make_op(HashMap::new());

        let result = opt_bool(&args, &op, "active").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_ok_text_format() {
        let result = ok_text(json!({"data": "test"}));
        assert!(result.is_object());
        assert!(result.get("content").is_some());
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
    }

    #[test]
    fn test_ok_text_contains_json() {
        let data = json!({"key": "value"});
        let result = ok_text(data);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("key"));
        assert!(text.contains("value"));
    }

    #[test]
    fn test_opt_vec_i64_success() {
        let args = json!({"ids": [1, 2, 3]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids").unwrap();
        assert_eq!(result, Some(vec![1, 2, 3]));
    }

    #[test]
    fn test_opt_vec_i64_missing_returns_none() {
        let args = json!({});
        let op = make_op(HashMap::new());

        let result = opt_vec_i64(&args, &op, "ids").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_opt_vec_i64_null_returns_none() {
        let args = json!({"ids": null});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_opt_vec_i64_invalid_item_returns_error() {
        let args = json!({"ids": [1, "two", 3]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids");
        assert!(result.is_err());
    }

    #[test]
    fn test_opt_vec_i64_empty_array() {
        let args = json!({"ids": []});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids").unwrap();
        assert_eq!(result, Some(vec![]));
    }

    #[test]
    fn test_opt_vec_i64_single_element() {
        let args = json!({"ids": [42]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids").unwrap();
        assert_eq!(result, Some(vec![42]));
    }

    #[test]
    fn test_opt_vec_i64_large_numbers() {
        let args = json!({"ids": [9223372036854775807i64, -9223372036854775808i64]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids").unwrap();
        assert_eq!(
            result,
            Some(vec![9223372036854775807i64, -9223372036854775808i64])
        );
    }

    #[test]
    fn test_opt_vec_i64_negative_numbers() {
        let args = json!({"ids": [-1, -100, -999]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids").unwrap();
        assert_eq!(result, Some(vec![-1, -100, -999]));
    }

    #[test]
    fn test_opt_vec_i64_mixed_signs() {
        let args = json!({"ids": [-5, 0, 10, -100, 100]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids").unwrap();
        assert_eq!(result, Some(vec![-5, 0, 10, -100, 100]));
    }

    #[test]
    fn test_opt_vec_i64_float_item_error() {
        let args = json!({"ids": [1, 2.5, 3]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids");
        assert!(result.is_err());
    }

    #[test]
    fn test_opt_vec_i64_boolean_item_error() {
        let args = json!({"ids": [1, true, 3]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids");
        assert!(result.is_err());
    }

    #[test]
    fn test_opt_vec_i64_nested_array_error() {
        let args = json!({"ids": [1, [2, 3], 4]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids");
        assert!(result.is_err());
    }

    #[test]
    fn test_opt_vec_i64_object_item_error() {
        let args = json!({"ids": [1, {"id": 2}, 3]});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids");
        assert!(result.is_err());
    }

    #[test]
    fn test_opt_vec_i64_large_array() {
        let ids: Vec<i64> = (0..1000).collect();
        let args = json!({"ids": ids.clone()});
        let mut map = HashMap::new();
        map.insert("ids".to_string(), "/ids".to_string());
        let op = make_op(map);

        let result = opt_vec_i64(&args, &op, "ids").unwrap();
        assert_eq!(result, Some(ids));
    }

    #[test]
    fn test_opt_vec_string_success() {
        let args = json!({"names": ["Alice", "Bob", "Charlie"]});
        let mut map = HashMap::new();
        map.insert("names".to_string(), "/names".to_string());
        let op = make_op(map);

        let result = opt_vec_string(&args, &op, "names").unwrap();
        assert_eq!(
            result,
            Some(vec![
                "Alice".to_string(),
                "Bob".to_string(),
                "Charlie".to_string()
            ])
        );
    }

    #[test]
    fn test_opt_vec_string_missing() {
        let args = json!({});
        let op = make_op(HashMap::new());

        let result = opt_vec_string(&args, &op, "names").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_opt_vec_string_null() {
        let args = json!({"names": null});
        let mut map = HashMap::new();
        map.insert("names".to_string(), "/names".to_string());
        let op = make_op(map);

        let result = opt_vec_string(&args, &op, "names").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_opt_vec_string_with_empty_string() {
        let args = json!({"names": ["", "test", ""]});
        let mut map = HashMap::new();
        map.insert("names".to_string(), "/names".to_string());
        let op = make_op(map);

        let result = opt_vec_string(&args, &op, "names").unwrap();
        assert_eq!(
            result,
            Some(vec!["".to_string(), "test".to_string(), "".to_string()])
        );
    }

    #[test]
    fn test_opt_vec_string_with_unicode() {
        let args = json!({"names": ["Alice", "Müller", "日本", "🚀"]});
        let mut map = HashMap::new();
        map.insert("names".to_string(), "/names".to_string());
        let op = make_op(map);

        let result = opt_vec_string(&args, &op, "names").unwrap();
        assert_eq!(
            result,
            Some(vec![
                "Alice".to_string(),
                "Müller".to_string(),
                "日本".to_string(),
                "🚀".to_string()
            ])
        );
    }

    #[test]
    fn test_opt_vec_string_integer_item_error() {
        let args = json!({"names": ["Alice", 123, "Bob"]});
        let mut map = HashMap::new();
        map.insert("names".to_string(), "/names".to_string());
        let op = make_op(map);

        let result = opt_vec_string(&args, &op, "names");
        assert!(result.is_err());
    }

    #[test]
    fn test_ok_text_with_complex_json() {
        let data = json!({
            "records": [
                {"id": 1, "name": "Test"},
                {"id": 2, "name": "Another"}
            ],
            "count": 2
        });
        let result = ok_text(data);
        assert!(result.is_object());
        assert!(result.get("content").is_some());
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.contains("records"));
        assert!(text.contains("Test"));
    }

    #[test]
    fn test_ok_text_with_nested_json() {
        let data = json!({
            "nested": {
                "deeply": {
                    "value": "found"
                }
            }
        });
        let result = ok_text(data);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("deeply"));
    }

    #[test]
    fn test_ok_text_with_array() {
        let data = json!([1, 2, 3, 4, 5]);
        let result = ok_text(data);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("1"));
    }

    #[test]
    fn test_ok_text_with_string_value() {
        let data = json!("test string");
        let result = ok_text(data);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("test string"));
    }

    #[test]
    fn test_ok_text_with_number() {
        let data = json!(42);
        let result = ok_text(data);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("42"));
    }

    #[test]
    fn test_ok_text_with_boolean() {
        let data = json!(true);
        let result = ok_text(data);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("true"));
    }

    #[test]
    fn test_ok_text_with_null() {
        let data = json!(null);
        let result = ok_text(data);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("null"));
    }

    #[test]
    fn test_req_str_with_empty_string() {
        let args = json!({"name": ""});
        let mut map = HashMap::new();
        map.insert("name".to_string(), "/name".to_string());
        let op = make_op(map);

        let result = req_str(&args, &op, "name").unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn test_opt_i64_zero() {
        let args = json!({"count": 0});
        let mut map = HashMap::new();
        map.insert("count".to_string(), "/count".to_string());
        let op = make_op(map);

        let result = opt_i64(&args, &op, "count").unwrap();
        assert_eq!(result, Some(0));
    }

    #[test]
    fn test_opt_i64_negative() {
        let args = json!({"count": -100});
        let mut map = HashMap::new();
        map.insert("count".to_string(), "/count".to_string());
        let op = make_op(map);

        let result = opt_i64(&args, &op, "count").unwrap();
        assert_eq!(result, Some(-100));
    }

    #[test]
    fn test_opt_bool_true() {
        let args = json!({"active": true});
        let mut map = HashMap::new();
        map.insert("active".to_string(), "/active".to_string());
        let op = make_op(map);

        let result = opt_bool(&args, &op, "active").unwrap();
        assert_eq!(result, Some(true));
    }

    #[test]
    fn test_opt_bool_false() {
        let args = json!({"active": false});
        let mut map = HashMap::new();
        map.insert("active".to_string(), "/active".to_string());
        let op = make_op(map);

        let result = opt_bool(&args, &op, "active").unwrap();
        assert_eq!(result, Some(false));
    }

    #[test]
    fn test_ptr_with_nested_path() {
        let args = json!({
            "data": {
                "user": {
                    "profile": {
                        "name": "John"
                    }
                }
            }
        });
        let mut map = HashMap::new();
        map.insert("key".to_string(), "/data/user/profile/name".to_string());
        let op = make_op(map);

        let result = ptr(&args, &op, "key");
        assert_eq!(result, Some(&json!("John")));
    }

    #[test]
    fn test_ptr_with_array_index() {
        let args = json!({
            "items": ["a", "b", "c"]
        });
        let mut map = HashMap::new();
        map.insert("key".to_string(), "/items/1".to_string());
        let op = make_op(map);

        let result = ptr(&args, &op, "key");
        assert_eq!(result, Some(&json!("b")));
    }

    #[test]
    fn test_deep_merge_values_recursively_preserves_defaults() {
        let defaults = json!({
            "limit": 20,
            "context": {
                "allowed_company_ids": [1],
                "lang": "en_US"
            },
            "fields": ["name"]
        });
        let args = json!({
            "context": {
                "lang": "id_ID"
            },
            "fields": ["display_name"],
            "offset": 5
        });

        let merged = deep_merge_values(defaults, args);

        assert_eq!(merged["limit"], json!(20));
        assert_eq!(merged["offset"], json!(5));
        assert_eq!(merged["context"]["allowed_company_ids"], json!([1]));
        assert_eq!(merged["context"]["lang"], json!("id_ID"));
        assert_eq!(merged["fields"], json!(["display_name"]));
    }

    #[test]
    fn test_apply_instance_tool_config_rejects_disabled_tool() {
        let pool = make_pool(Some(InstanceToolConfig {
            disabled_tools: vec!["odoo_create".to_string()],
            disabled_packs: Vec::new(),
            defaults: HashMap::new(),
            execute_allowlist: Vec::new(),
        }));

        let error = pool
            .apply_instance_tool_config(
                "school-prod",
                &make_tool("odoo_create", "create"),
                json!({ "instance": "school-prod" }),
            )
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Tool 'odoo_create' is disabled for instance 'school-prod'")
        );
    }

    #[test]
    fn test_apply_instance_tool_config_merges_defaults_with_call_precedence() {
        let mut defaults = HashMap::new();
        defaults.insert(
            "odoo_search_read".to_string(),
            json!({
                "limit": 20,
                "context": {
                    "allowed_company_ids": [1],
                    "lang": "en_US"
                },
                "fields": ["name"]
            }),
        );

        let pool = make_pool(Some(InstanceToolConfig {
            disabled_tools: Vec::new(),
            disabled_packs: Vec::new(),
            defaults,
            execute_allowlist: Vec::new(),
        }));

        let merged = pool
            .apply_instance_tool_config(
                "school-prod",
                &make_tool("odoo_search_read", "search_read"),
                json!({
                    "instance": "school-prod",
                    "context": {
                        "lang": "id_ID"
                    },
                    "fields": ["display_name"],
                    "offset": 5
                }),
            )
            .unwrap();

        assert_eq!(merged["instance"], json!("school-prod"));
        assert_eq!(merged["limit"], json!(20));
        assert_eq!(merged["offset"], json!(5));
        assert_eq!(merged["context"]["allowed_company_ids"], json!([1]));
        assert_eq!(merged["context"]["lang"], json!("id_ID"));
        assert_eq!(merged["fields"], json!(["display_name"]));
    }

    #[test]
    fn read_only_instance_rejects_mutating_tools() {
        let pool = make_pool(None);
        pool.env
            .write()
            .unwrap()
            .instances
            .get_mut("school-prod")
            .unwrap()
            .read_only = true;

        let error = pool
            .apply_instance_tool_config(
                "school-prod",
                &make_tool("odoo_create", "create"),
                json!({}),
            )
            .unwrap_err();

        assert!(error.to_string().contains("read-only instance"));
        assert!(pool.all_instances_read_only());
        assert!(pool.instance_is_read_only("school-prod"));
    }

    #[test]
    fn execute_is_denied_unless_model_and_method_are_allowlisted() {
        let pool = make_pool(Some(InstanceToolConfig {
            disabled_tools: Vec::new(),
            disabled_packs: Vec::new(),
            defaults: HashMap::new(),
            execute_allowlist: vec![crate::odoo::config::ExecuteAllowlistEntry {
                model: "sale.order".to_string(),
                methods: vec!["action_confirm".to_string()],
            }],
        }));

        assert!(pool.execute_allowed("school-prod", "sale.order", "action_confirm"));
        assert!(!pool.execute_allowed("school-prod", "sale.order", "unlink"));
        assert!(!pool.execute_allowed("school-prod", "res.partner", "action_confirm"));
    }

    #[tokio::test]
    async fn workflow_action_runs_builtin_pair_without_tool_config() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/json/2/sale.order/action_confirm"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
            .expect(1)
            .mount(&server)
            .await;
        let pool = workflow_pool(&server.uri(), None);
        let result = call_workflow(&pool, "sale.order", "action_confirm").await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn workflow_action_runs_custom_pair_from_execute_allowlist() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/json/2/x.custom/button_go"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
            .expect(1)
            .mount(&server)
            .await;
        let pool = workflow_pool(
            &server.uri(),
            Some(vec![crate::odoo::config::ExecuteAllowlistEntry {
                model: "x.custom".to_string(),
                methods: vec!["button_go".to_string()],
            }]),
        );
        let result = call_workflow(&pool, "x.custom", "button_go").await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn workflow_action_refuses_pairs_outside_both_lists_without_network() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
            .expect(0)
            .mount(&server)
            .await;
        let pool = workflow_pool(&server.uri(), None);

        for (model, action) in [
            ("sale.order", "unlink"),
            ("sale.order", "write"),
            ("res.partner", "action_confirm"),
            ("x.custom", "button_go"),
        ] {
            let error = call_workflow(&pool, model, action).await.unwrap_err();
            let message = error.to_string();
            assert!(message.contains(&format!("'{action}'")), "{message}");
            assert!(message.contains(&format!("'{model}'")), "{message}");
            assert!(message.contains("'school-prod'"), "{message}");
            assert!(message.contains("toolConfig.executeAllowlist"), "{message}");
        }
    }

    #[tokio::test]
    async fn execute_does_not_inherit_builtin_workflow_actions() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
            .expect(0)
            .mount(&server)
            .await;
        let pool = workflow_pool(&server.uri(), None);
        let mut tool = make_tool("odoo_execute", "execute");
        tool.op.map.insert("instance".into(), "/instance".into());
        tool.op.map.insert("model".into(), "/model".into());
        tool.op.map.insert("method".into(), "/method".into());
        let error = call_tool(
            &pool,
            &tool,
            json!({"instance": "school-prod", "model": "sale.order", "method": "action_confirm", "args": [[1]]}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("not allowlisted"), "{error}");
    }

    fn workflow_pool(
        url: &str,
        execute_allowlist: Option<Vec<crate::odoo::config::ExecuteAllowlistEntry>>,
    ) -> OdooClientPool {
        let mut instances = HashMap::new();
        instances.insert(
            "school-prod".to_string(),
            OdooInstanceConfig {
                url: url.to_string(),
                db: Some("school".to_string()),
                api_key: Some("secret".to_string()),
                username: None,
                password: None,
                version: Some("19".to_string()),
                protocol: Default::default(),
                timeout_ms: Some(5000),
                max_retries: Some(0),
                tool_config: execute_allowlist.map(|allow| InstanceToolConfig {
                    disabled_tools: Vec::new(),
                    disabled_packs: Vec::new(),
                    defaults: HashMap::new(),
                    execute_allowlist: allow,
                }),
                read_only: false,
                tags: Vec::new(),
                aliases: Vec::new(),
                extra: HashMap::new(),
            },
        );
        OdooClientPool::from_config(OdooEnvConfig { instances })
    }

    async fn call_workflow(
        pool: &OdooClientPool,
        model: &str,
        action: &str,
    ) -> Result<Value, OdooError> {
        let mut tool = make_tool("odoo_workflow_action", "workflow_action");
        tool.op.map.insert("instance".into(), "/instance".into());
        tool.op.map.insert("model".into(), "/model".into());
        tool.op.map.insert("ids".into(), "/ids".into());
        tool.op.map.insert("action".into(), "/action".into());
        call_tool(
            pool,
            &tool,
            json!({"instance": "school-prod", "model": model, "ids": [1], "action": action}),
        )
        .await
    }

    #[test]
    fn execute_is_denied_when_allowlist_is_empty() {
        let without_tool_config = make_pool(None);
        assert!(!without_tool_config.execute_allowed(
            "school-prod",
            "sale.order",
            "action_confirm"
        ));

        let empty_allowlist = make_pool(Some(InstanceToolConfig {
            disabled_tools: Vec::new(),
            disabled_packs: Vec::new(),
            defaults: HashMap::new(),
            execute_allowlist: Vec::new(),
        }));
        assert!(!empty_allowlist.execute_allowed("school-prod", "sale.order", "action_confirm"));
    }

    #[tokio::test]
    async fn direct_call_denies_tool_with_missing_module() {
        let pool = make_pool(None);
        pool.module_snapshots
            .success(
                "school-prod",
                Some("19".into()),
                None,
                "community".into(),
                BTreeSet::from(["base".into()]),
            )
            .await;
        let mut tool = make_tool("stock_tool", "search");
        tool.required_modules = vec!["stock".into()];
        tool.op.map.insert("instance".into(), "/instance".into());

        let error = call_tool(
            &pool,
            &tool,
            json!({"instance": "school-prod", "model": "stock.quant"}),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("missing_modules (stock)"));
    }
}

#[cfg(test)]
mod access_rules_tests {
    use super::*;
    use crate::odoo::config::{OdooInstanceConfig, OdooProtocol};
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn run(has_ir_access: bool) -> (MockServer, Value) {
        let server = MockServer::start().await;
        let reply = |body: Value| ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("POST"))
            .and(path("/json/2/ir.model/search_count"))
            .respond_with(reply(json!(if has_ir_access { 1 } else { 0 })))
            .mount(&server)
            .await;
        for model in ["ir.access", "ir.model.access", "ir.rule"] {
            let prefix = if model == "ir.access" {
                "for_"
            } else {
                "perm_"
            };
            Mock::given(method("POST"))
                .and(path(format!("/json/2/{model}/search_read")))
                .and(body_partial_json(json!({"domain": [
                    ["model_id.model", "=", "res.partner"], [format!("{prefix}write"), "=", true]
                ]})))
                .respond_with(reply(json!([{"name": model}])))
                .mount(&server)
                .await;
        }
        let mut instances = HashMap::new();
        instances.insert(
            "test".into(),
            OdooInstanceConfig {
                url: server.uri(),
                db: Some("db".into()),
                api_key: Some("key".into()),
                username: None,
                password: None,
                version: Some("20".into()),
                protocol: OdooProtocol::Json2,
                timeout_ms: Some(5000),
                max_retries: Some(0),
                tool_config: None,
                read_only: false,
                tags: vec![],
                aliases: vec![],
                extra: HashMap::new(),
            },
        );
        let pool = OdooClientPool::from_config(OdooEnvConfig { instances });
        let op = OpSpec {
            op_type: "access_rules".into(),
            map: HashMap::from([
                ("instance".into(), "/instance".into()),
                ("model".into(), "/model".into()),
                ("operation".into(), "/operation".into()),
            ]),
        };
        let args = json!({"instance": "test", "model": "res.partner", "operation": "write"});
        let result = execute_op(&pool, &op, args).await.unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        (server, serde_json::from_str(text).unwrap())
    }

    #[tokio::test]
    async fn test_should_read_ir_access_when_present_else_legacy_models() {
        let (_server, modern) = run(true).await;
        assert_eq!(modern["source"], "ir.access");
        assert_eq!(modern["access"], json!([{"name": "ir.access"}]));

        let (_server, legacy) = run(false).await;
        assert_eq!(legacy["source"], "ir.model.access+ir.rule");
        assert_eq!(legacy["access"], json!([{"name": "ir.model.access"}]));
        assert_eq!(legacy["rules"], json!([{"name": "ir.rule"}]));
    }
}
