//! Agent-facing ergonomics: field hints, metadata filtering and caching, search_read defaults,
//! and the instance listing. Every test runs against a wiremock Odoo server.

use rust_mcp::mcp::registry::ToolDef;
use rust_mcp::mcp::tools::{OdooClientPool, call_tool};
use serde_json::{Value, json};
use std::sync::Mutex;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serialises the `ODOO_INSTANCES_JSON` mutation so parallel tests cannot read each other's file.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Builds a pool whose only instance `test` points at the mock server, via `from_env`.
fn pool_for(server: &MockServer) -> (OdooClientPool, tempfile::TempDir) {
    pool_with_instance(json!({
        "url": server.uri(),
        "db": "db",
        "apiKey": "key",
        "version": "20",
        "protocol": "json2",
        "timeout_ms": 5000,
        "max_retries": 0,
        "readOnly": true,
        "tags": ["staging"],
    }))
}

fn pool_with_instance(instance: Value) -> (OdooClientPool, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("instances.json");
    std::fs::write(&path, json!({"test": instance}).to_string()).unwrap();
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: serialised by ENV_LOCK; the pool copies the config during from_env.
    unsafe { std::env::set_var("ODOO_INSTANCES_JSON", &path) };
    let pool = OdooClientPool::from_env().unwrap();
    (pool, temp)
}

fn tool(name: &str, op_type: &str, map: Value) -> ToolDef {
    serde_json::from_value(json!({
        "name": name,
        "description": "",
        "inputSchema": {"type": "object"},
        "op": {"type": op_type, "map": map},
    }))
    .unwrap()
}

fn text(result: &Value) -> Value {
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn fields_fixture() -> Value {
    json!({
        "groups_id": {"type": "many2many", "string": "Groups", "store": true},
        "cost_input": {"type": "float", "string": "Input cost", "store": true},
        "name": {"type": "char", "string": "Name", "store": true},
        "login": {"type": "char", "string": "Login", "store": true},
    })
}

async fn mount_model(server: &MockServer, model: &str, fields: Value) {
    let escaped = model.replace('.', r"\.");
    Mock::given(method("POST"))
        .and(wiremock::matchers::path_regex(format!(
            r"/json/2/{escaped}/fields_get"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(fields))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/json/2/ir.model/search_read"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"name": "Model"}])))
        .mount(server)
        .await;
}

fn search_read_tool() -> ToolDef {
    tool(
        "odoo_search_read",
        "search_read",
        json!({"instance": "/instance", "model": "/model", "domain": "/domain", "fields": "/fields", "limit": "/limit", "offset": "/offset"}),
    )
}

#[tokio::test]
async fn invalid_field_error_suggests_close_field_names() {
    let server = MockServer::start().await;
    mount_model(&server, "res.users", fields_fixture()).await;
    Mock::given(method("POST"))
        .and(path("/json/2/res.users/search_read"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "message": "Invalid field 'group_ids' on model 'res.users'"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (pool, _config) = pool_for(&server);

    let error = call_tool(
        &pool,
        &search_read_tool(),
        json!({"instance": "test", "model": "res.users", "fields": ["group_ids"]}),
    )
    .await
    .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("Invalid field 'group_ids' on model 'res.users'"),
        "{message}"
    );
    assert!(message.ends_with(". Did you mean: groups_id?"), "{message}");
}

#[tokio::test]
async fn invalid_leaf_error_suggests_names_and_keeps_api_status() {
    let server = MockServer::start().await;
    mount_model(&server, "res.users", fields_fixture()).await;
    Mock::given(method("POST"))
        .and(path("/json/2/res.users/search_read"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "message": "Invalid field res.users.input_cost in leaf ('input_cost', '=', 1)"
        })))
        .mount(&server)
        .await;
    let (pool, _config) = pool_for(&server);

    let error = call_tool(
        &pool,
        &search_read_tool(),
        json!({"instance": "test", "model": "res.users", "domain": [["input_cost", "=", 1]]}),
    )
    .await
    .unwrap_err();

    match &error {
        rust_mcp::odoo::types::OdooError::Api {
            status, message, ..
        } => {
            assert_eq!(*status, 400);
            assert!(
                message.ends_with(". Did you mean: cost_input?"),
                "{message}"
            );
        }
        other => panic!("expected Api error, got {other:?}"),
    }
}

#[tokio::test]
async fn invalid_field_error_without_close_name_is_unchanged() {
    let server = MockServer::start().await;
    mount_model(&server, "res.users", fields_fixture()).await;
    Mock::given(method("POST"))
        .and(path("/json/2/res.users/search_read"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "message": "Invalid field 'qqqqqqqqqqqq' on model 'res.users'"
        })))
        .mount(&server)
        .await;
    let (pool, _config) = pool_for(&server);

    let error = call_tool(
        &pool,
        &search_read_tool(),
        json!({"instance": "test", "model": "res.users", "fields": ["qqqqqqqqqqqq"]}),
    )
    .await
    .unwrap_err();

    assert!(
        error.to_string().ends_with("on model 'res.users'"),
        "{error}"
    );
}

#[tokio::test]
async fn metadata_returns_only_requested_fields_and_lists_unknown_ones() {
    let server = MockServer::start().await;
    mount_model(&server, "res.users", fields_fixture()).await;
    let (pool, _config) = pool_for(&server);
    let op = tool(
        "odoo_get_model_metadata",
        "get_model_metadata",
        json!({"instance": "/instance", "model": "/model", "fields": "/fields"}),
    );

    let result = call_tool(
        &pool,
        &op,
        json!({"instance": "test", "model": "res.users", "fields": ["name", "nope"]}),
    )
    .await
    .unwrap();
    let body = text(&result);

    assert_eq!(body["model"]["fields"].as_object().unwrap().len(), 1);
    assert_eq!(body["model"]["fields"]["name"]["type"], "char");
    assert_eq!(body["unknownFields"], json!(["nope"]));
}

#[tokio::test]
async fn metadata_without_fields_returns_every_field_and_cache_keeps_full_set() {
    let server = MockServer::start().await;
    mount_model(&server, "res.users", fields_fixture()).await;
    let (pool, _config) = pool_for(&server);
    let op = tool(
        "odoo_get_model_metadata",
        "get_model_metadata",
        json!({"instance": "/instance", "model": "/model", "fields": "/fields"}),
    );

    let filtered = text(
        &call_tool(
            &pool,
            &op,
            json!({"instance": "test", "model": "res.users", "fields": ["name"]}),
        )
        .await
        .unwrap(),
    );
    let full = text(
        &call_tool(
            &pool,
            &op,
            json!({"instance": "test", "model": "res.users"}),
        )
        .await
        .unwrap(),
    );

    assert_eq!(filtered["model"]["fields"].as_object().unwrap().len(), 1);
    assert_eq!(full["model"]["fields"].as_object().unwrap().len(), 4);
    assert!(full.get("unknownFields").is_none());
}

#[tokio::test]
async fn metadata_with_context_bypasses_the_cache() {
    let server = MockServer::start().await;
    mount_model(&server, "res.users", fields_fixture()).await;
    let (pool, _config) = pool_for(&server);
    let op = tool(
        "odoo_get_model_metadata",
        "get_model_metadata",
        json!({"instance": "/instance", "model": "/model", "context": "/context"}),
    );
    let args = json!({"instance": "test", "model": "res.users", "context": {"lang": "fr_FR"}});

    call_tool(&pool, &op, args.clone()).await.unwrap();
    call_tool(&pool, &op, args).await.unwrap();

    assert!(pool.metadata_cache.is_empty().await);
    let fields_requests = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("/fields_get"))
        .count();
    assert_eq!(fields_requests, 2);
}

#[tokio::test]
async fn fields_get_requests_the_shared_attribute_list() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/json/2/res.users/fields_get"))
        .and(body_partial_json(json!({
            "attributes": ["string", "type", "help", "required", "readonly", "relation", "selection", "store", "aggregator", "group_operator"]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(fields_fixture()))
        .expect(1)
        .mount(&server)
        .await;
    let (pool, _config) = pool_for(&server);
    let client = pool.get("test").await.unwrap();

    client.fields_get("res.users", None).await.unwrap();
}

#[tokio::test]
async fn search_read_without_limit_fetches_one_extra_and_reports_more() {
    let server = MockServer::start().await;
    let records: Vec<Value> = (1..=81).map(|id| json!({"id": id})).collect();
    Mock::given(method("POST"))
        .and(path("/json/2/res.users/search_read"))
        .and(body_partial_json(json!({"limit": 81})))
        .respond_with(ResponseTemplate::new(200).set_body_json(records))
        .expect(1)
        .mount(&server)
        .await;
    let (pool, _config) = pool_for(&server);

    let body = text(
        &call_tool(
            &pool,
            &search_read_tool(),
            json!({"instance": "test", "model": "res.users"}),
        )
        .await
        .unwrap(),
    );

    assert_eq!(body["count"], 80);
    assert_eq!(body["records"].as_array().unwrap().len(), 80);
    assert_eq!(body["has_more"], true);
    assert!(body["note"].as_str().unwrap().contains("limit and offset"));
}

#[tokio::test]
async fn search_read_without_limit_and_few_records_reports_no_more() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/json/2/res.users/search_read"))
        .and(body_partial_json(json!({"limit": 81})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": 1}, {"id": 2}])))
        .mount(&server)
        .await;
    let (pool, _config) = pool_for(&server);

    let body = text(
        &call_tool(
            &pool,
            &search_read_tool(),
            json!({"instance": "test", "model": "res.users"}),
        )
        .await
        .unwrap(),
    );

    assert_eq!(body["count"], 2);
    assert_eq!(body["has_more"], false);
    assert!(body.get("note").is_none());
}

#[tokio::test]
async fn search_read_with_explicit_limit_is_passed_through_unchanged() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/json/2/res.users/search_read"))
        .and(body_partial_json(json!({"limit": 0})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"id": 1}])))
        .expect(1)
        .mount(&server)
        .await;
    let (pool, _config) = pool_for(&server);

    let body = text(
        &call_tool(
            &pool,
            &search_read_tool(),
            json!({"instance": "test", "model": "res.users", "limit": 0}),
        )
        .await
        .unwrap(),
    );

    assert_eq!(body, json!({"records": [{"id": 1}], "count": 1}));
}

#[tokio::test]
async fn list_instances_returns_safe_summaries_without_network() {
    // The instance points at a port nothing listens on: the op must not depend on the network.
    let (pool, _config) = pool_with_instance(json!({
        "url": "http://127.0.0.1:9",
        "db": "secret-db",
        "apiKey": "secret-key",
        "username": "secret-user",
        "password": "secret-pass",
        "version": "20",
        "readOnly": true,
        "tags": ["staging"],
    }));
    let op = tool("odoo_list_instances", "list_instances", json!({}));

    let body = text(&call_tool(&pool, &op, json!({})).await.unwrap());

    assert_eq!(
        body,
        json!({"instances": [{"name": "test", "version": "20", "readOnly": true, "tags": ["staging"]}]})
    );
    let raw = body.to_string();
    for secret in [
        "127.0.0.1",
        "secret-db",
        "secret-key",
        "secret-user",
        "secret-pass",
    ] {
        assert!(!raw.contains(secret), "leaked {secret}: {raw}");
    }
    for field in ["apiKey", "username", "password", "\"url\"", "\"db\""] {
        assert!(!raw.contains(field), "leaked {field}: {raw}");
    }
}
