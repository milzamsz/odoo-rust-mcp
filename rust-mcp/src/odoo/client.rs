use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use serde_json::{Value, json};
use url::Url;

use super::version::{ServerVersionInfo, fetch_version_info};

use super::config::OdooInstanceConfig;
use super::types::{FIELDS_GET_ATTRIBUTES, OdooError, OdooErrorBody, OdooResult};

#[derive(Clone, Copy)]
enum RetryMode {
    Safe,
    Never,
}

#[derive(Clone)]
pub struct OdooHttpClient {
    base_url: Url, // e.g. https://mycompany.example.com
    db: Option<String>,
    api_key: String,
    http: reqwest::Client,
    max_retries: usize,
}

impl OdooHttpClient {
    pub async fn version_info(&self) -> OdooResult<ServerVersionInfo> {
        fetch_version_info(&self.http, &self.base_url).await
    }

    pub fn new(cfg: &OdooInstanceConfig) -> anyhow::Result<Self> {
        let mut base_url = Url::parse(&cfg.url)
            .map_err(|e| anyhow::anyhow!("Invalid Odoo url '{}': {e}", cfg.url))?;
        // Normalize to origin (strip path/query), but keep scheme/host/port.
        base_url.set_path("");
        base_url.set_query(None);
        base_url.set_fragment(None);

        let api_key = cfg
            .api_key
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Missing api key for instance url={}", cfg.url))?;

        let timeout = Duration::from_millis(cfg.timeout_ms.unwrap_or(30_000));
        let max_retries = cfg.max_retries.unwrap_or(3);

        let http = reqwest::Client::builder()
            .timeout(timeout)
            .cookie_store(true)
            .build()?;

        Ok(Self {
            base_url,
            db: cfg.db.clone(),
            api_key,
            http,
            max_retries,
        })
    }

    fn headers(&self) -> anyhow::Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("bearer {}", self.api_key))
                .map_err(|e| anyhow::anyhow!("Invalid Authorization header value: {e}"))?,
        );
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        headers.insert(USER_AGENT, HeaderValue::from_static("odoo-mcp-rust/0.1"));
        if let Some(db) = &self.db
            && !db.trim().is_empty()
        {
            headers.insert(
                "X-Odoo-Database",
                HeaderValue::from_str(db)
                    .map_err(|e| anyhow::anyhow!("Invalid X-Odoo-Database header: {e}"))?,
            );
        }
        Ok(headers)
    }

    fn endpoint(&self, model: &str, method: &str) -> anyhow::Result<Url> {
        let mut url = self.base_url.clone();
        url.set_path(&format!("/json/2/{model}/{method}"));
        Ok(url)
    }

    fn build_api_error(&self, status: reqwest::StatusCode, url: &Url, text: &str) -> OdooError {
        let parsed_err: Option<OdooErrorBody> = serde_json::from_str(text).ok();
        let message = if text.trim().is_empty() {
            self.empty_json2_error_message(status, url)
        } else {
            parsed_err
                .as_ref()
                .and_then(|body| body.message.clone())
                .unwrap_or_else(|| text.to_string())
        };
        let message = if status == reqwest::StatusCode::UNAUTHORIZED {
            format!(
                "{message}. Odoo 20 only accepts API keys created with the \"rpc\" scope on /json/2; MCP-scope keys are rejected. Check the key is not expired or revoked."
            )
        } else {
            message
        };

        OdooError::Api {
            status: status.as_u16(),
            message,
            body: parsed_err,
        }
    }

    fn empty_json2_error_message(&self, status: reqwest::StatusCode, url: &Url) -> String {
        let mut message = format!(
            "JSON-2 request to {} returned HTTP {} with an empty response body",
            url,
            status.as_u16()
        );

        if let Some(db) = self.db.as_deref().filter(|db| !db.trim().is_empty()) {
            message.push_str(&format!(" while using database '{db}'"));
            if status == reqwest::StatusCode::NOT_FOUND {
                message.push_str(
                    ". Odoo 19 custom-domain instances may respond with HTTP 404 when the X-Odoo-Database header does not exactly match the database name. Verify the database name or leave it blank for single-tenant/custom-domain setups.",
                );
                return message;
            }
        }

        message.push('.');
        message
    }

    async fn post_json2_raw(
        &self,
        model: &str,
        method: &str,
        body: Value,
        retry_mode: RetryMode,
    ) -> OdooResult<Value> {
        let url = self
            .endpoint(model, method)
            .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;
        self.post_url_raw(url, body, retry_mode).await
    }

    async fn post_url_raw(
        &self,
        url: Url,
        body: Value,
        retry_mode: RetryMode,
    ) -> OdooResult<Value> {
        let headers = self
            .headers()
            .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

        let mut last_err: Option<OdooError> = None;

        let max_retries = match retry_mode {
            RetryMode::Safe => self.max_retries,
            RetryMode::Never => 0,
        };
        for attempt in 0..=max_retries {
            let resp = self
                .http
                .post(url.clone())
                .headers(headers.clone())
                .json(&body)
                .send()
                .await;

            match resp {
                Ok(r) => {
                    let status = r.status();
                    let text = r.text().await.unwrap_or_default();
                    if status.is_success() {
                        let v: Value = serde_json::from_str(&text).map_err(|e| {
                            OdooError::InvalidResponse(format!(
                                "Failed to parse JSON response: {e}. Body: {text}"
                            ))
                        })?;
                        return Ok(v);
                    }

                    let err = self.build_api_error(status, &url, &text);

                    // Retry on 5xx and 429; do not retry auth/4xx.
                    if status.is_server_error() || status.as_u16() == 429 {
                        last_err = Some(err);
                    } else {
                        return Err(err);
                    }
                }
                Err(e) => {
                    // Retry on transport-level errors.
                    last_err = Some(OdooError::Http(e));
                }
            }

            if attempt < max_retries {
                // Exponential backoff: 250ms, 500ms, 1s, 2s...
                let backoff_ms = 250u64.saturating_mul(2u64.saturating_pow(attempt as u32));
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            }
        }

        Err(last_err.unwrap_or_else(|| {
            OdooError::InvalidResponse("Request failed without error details".to_string())
        }))
    }

    /// Model fields and method signatures from the `api_doc` module (Odoo 19+).
    pub async fn doc_model(&self, model: &str) -> OdooResult<Value> {
        let mut url = self.base_url.clone();
        url.set_path(&format!("/doc-bearer/{model}.json"));
        self.post_url_raw(url, json!({}), RetryMode::Safe).await
    }

    pub async fn download_report_pdf(&self, report_name: &str, ids: &[i64]) -> OdooResult<Vec<u8>> {
        let mut url = self.base_url.clone();
        let ids_csv = ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        url.set_path(&format!("/report/pdf/{report_name}/{ids_csv}"));

        let headers = self
            .headers()
            .map_err(|e| OdooError::InvalidResponse(e.to_string()))?;

        let mut last_err: Option<OdooError> = None;
        for attempt in 0..=self.max_retries {
            let resp = self
                .http
                .get(url.clone())
                .headers(headers.clone())
                .send()
                .await;
            match resp {
                Ok(r) => {
                    let status = r.status();
                    let is_pdf = r
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.starts_with("application/pdf"));
                    // Odoo 19/20 redirect /report/pdf to the login page for API keys; don't return that HTML as a PDF.
                    if status.is_success() && !is_pdf {
                        return Err(OdooError::InvalidResponse(format!(
                            "{url} did not return a PDF (Odoo redirected to the login page). Odoo 19+ does not accept API keys on /report/pdf; use a username/password instance for reports."
                        )));
                    }
                    if status.is_success() {
                        let bytes = r.bytes().await.map_err(OdooError::Http)?;
                        return Ok(bytes.to_vec());
                    }

                    let text = r.text().await.unwrap_or_default();
                    let parsed_err: Option<OdooErrorBody> = serde_json::from_str(&text).ok();
                    let message = parsed_err
                        .as_ref()
                        .and_then(|b| b.message.clone())
                        .unwrap_or_else(|| text.clone());

                    let err = OdooError::Api {
                        status: status.as_u16(),
                        message,
                        body: parsed_err,
                    };

                    if status.is_server_error() || status.as_u16() == 429 {
                        last_err = Some(err);
                    } else {
                        return Err(err);
                    }
                }
                Err(e) => {
                    last_err = Some(OdooError::Http(e));
                }
            }

            if attempt < self.max_retries {
                let backoff_ms = 250u64.saturating_mul(2u64.saturating_pow(attempt as u32));
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            }
        }

        Err(last_err.unwrap_or_else(|| {
            OdooError::InvalidResponse("Request failed without error details".to_string())
        }))
    }

    pub async fn search(
        &self,
        model: &str,
        domain: Option<Value>,
        limit: Option<i64>,
        offset: Option<i64>,
        order: Option<String>,
        context: Option<Value>,
    ) -> OdooResult<Vec<i64>> {
        let mut body = json!({});
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        // `domain` is a required positional argument of search/search_count on JSON-2.
        body["domain"] = domain.unwrap_or_else(|| json!([]));
        if let Some(v) = limit {
            body["limit"] = json!(v);
        }
        if let Some(v) = offset {
            body["offset"] = json!(v);
        }
        if let Some(v) = order {
            body["order"] = json!(v);
        }

        let v = self
            .post_json2_raw(model, "search", body, RetryMode::Safe)
            .await?;
        serde_json::from_value(v).map_err(|e| {
            OdooError::InvalidResponse(format!("Expected array of ids from search: {e}"))
        })
    }

    pub async fn search_read(
        &self,
        model: &str,
        domain: Option<Value>,
        fields: Option<Vec<String>>,
        limit: Option<i64>,
        offset: Option<i64>,
        order: Option<String>,
        context: Option<Value>,
    ) -> OdooResult<Value> {
        let mut body = json!({});
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        // `domain` is a required positional argument of search/search_count on JSON-2.
        body["domain"] = domain.unwrap_or_else(|| json!([]));
        if let Some(v) = fields {
            body["fields"] = json!(v);
        }
        if let Some(v) = limit {
            body["limit"] = json!(v);
        }
        if let Some(v) = offset {
            body["offset"] = json!(v);
        }
        if let Some(v) = order {
            body["order"] = json!(v);
        }

        self.post_json2_raw(model, "search_read", body, RetryMode::Safe)
            .await
    }

    pub async fn read(
        &self,
        model: &str,
        ids: Vec<i64>,
        fields: Option<Vec<String>>,
        context: Option<Value>,
    ) -> OdooResult<Value> {
        let mut body = json!({ "ids": ids });
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        if let Some(v) = fields {
            body["fields"] = json!(v);
        }

        self.post_json2_raw(model, "read", body, RetryMode::Safe)
            .await
    }

    pub async fn create(
        &self,
        model: &str,
        values: Value,
        context: Option<Value>,
    ) -> OdooResult<i64> {
        // Odoo signature is create(vals_list)
        // vals_list should be an array of objects, but we accept a single object for convenience
        let vals_list = if values.is_array() {
            values
        } else {
            json!([values])
        };
        let mut body = json!({ "vals_list": vals_list });
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        let v = self
            .post_json2_raw(model, "create", body, RetryMode::Never)
            .await?;

        // Odoo v19 /json/2/ create returns an array of IDs, e.g. [42]
        // We handle both array and single integer for compatibility
        if let Some(arr) = v.as_array() {
            if let Some(first) = arr.first() {
                return first.as_i64().ok_or_else(|| {
                    OdooError::InvalidResponse(format!(
                        "Expected created id (number) in array from create, got: {v}"
                    ))
                });
            }
            return Err(OdooError::InvalidResponse(
                "create returned empty array".to_string(),
            ));
        }

        // Fallback: try to parse as single integer (for potential future API changes)
        serde_json::from_value(v.clone()).map_err(|e| {
            OdooError::InvalidResponse(format!(
                "Expected created id (number or array) from create: {e}. Got: {v}"
            ))
        })
    }

    pub async fn write(
        &self,
        model: &str,
        ids: Vec<i64>,
        values: Value,
        context: Option<Value>,
    ) -> OdooResult<bool> {
        // Odoo signature is write(vals)
        let mut body = json!({ "ids": ids, "vals": values });
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        let v = self
            .post_json2_raw(model, "write", body, RetryMode::Never)
            .await?;
        serde_json::from_value(v)
            .map_err(|e| OdooError::InvalidResponse(format!("Expected boolean from write: {e}")))
    }

    pub async fn unlink(
        &self,
        model: &str,
        ids: Vec<i64>,
        context: Option<Value>,
    ) -> OdooResult<bool> {
        let mut body = json!({ "ids": ids });
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        let v = self
            .post_json2_raw(model, "unlink", body, RetryMode::Never)
            .await?;
        serde_json::from_value(v)
            .map_err(|e| OdooError::InvalidResponse(format!("Expected boolean from unlink: {e}")))
    }

    pub async fn search_count(
        &self,
        model: &str,
        domain: Option<Value>,
        context: Option<Value>,
    ) -> OdooResult<i64> {
        let mut body = json!({});
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        // `domain` is a required positional argument of search/search_count on JSON-2.
        body["domain"] = domain.unwrap_or_else(|| json!([]));
        let v = self
            .post_json2_raw(model, "search_count", body, RetryMode::Safe)
            .await?;
        serde_json::from_value(v).map_err(|e| {
            OdooError::InvalidResponse(format!("Expected count (number) from search_count: {e}"))
        })
    }

    pub async fn fields_get(&self, model: &str, context: Option<Value>) -> OdooResult<Value> {
        // fields_get(allfields=None, attributes=FIELDS_GET_ATTRIBUTES)
        let mut body = json!({ "attributes": FIELDS_GET_ATTRIBUTES });
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        self.post_json2_raw(model, "fields_get", body, RetryMode::Safe)
            .await
    }

    pub async fn call_named(
        &self,
        model: &str,
        method: &str,
        ids: Option<Vec<i64>>,
        params: serde_json::Map<String, Value>,
        context: Option<Value>,
    ) -> OdooResult<Value> {
        let mut body = Value::Object(params);
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        if let Some(ids) = ids {
            body["ids"] = json!(ids);
        }
        self.post_json2_raw(model, method, body, RetryMode::Never)
            .await
    }

    /// name_search - Search by name with autocomplete-style matching
    pub async fn name_search(
        &self,
        model: &str,
        name: Option<String>,
        args: Option<Value>,
        operator: Option<String>,
        limit: Option<i64>,
        context: Option<Value>,
    ) -> OdooResult<Value> {
        let mut body = json!({});
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        if let Some(n) = name {
            body["name"] = json!(n);
        }
        // JSON-2 is Odoo 19+, where the parameter is `domain` (renamed from `args` in 17).
        if let Some(a) = args {
            body["domain"] = a;
        }
        if let Some(op) = operator {
            body["operator"] = json!(op);
        }
        if let Some(l) = limit {
            body["limit"] = json!(l);
        }
        self.post_json2_raw(model, "name_search", body, RetryMode::Safe)
            .await
    }

    /// default_get - Get default values for new records
    pub async fn default_get(
        &self,
        model: &str,
        fields_list: Vec<String>,
        context: Option<Value>,
    ) -> OdooResult<Value> {
        // `fields_list` was renamed `fields` in Odoo 19, the first JSON-2 version.
        let mut body = json!({ "fields": fields_list });
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        self.post_json2_raw(model, "default_get", body, RetryMode::Safe)
            .await
    }

    /// copy - Duplicate a record
    pub async fn copy(
        &self,
        model: &str,
        id: i64,
        default: Option<Value>,
        context: Option<Value>,
    ) -> OdooResult<i64> {
        let mut body = json!({ "ids": [id] });
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        if let Some(d) = default {
            body["default"] = d;
        }
        let v = self
            .post_json2_raw(model, "copy", body, RetryMode::Never)
            .await?;

        // Handle both array and single integer response
        if let Some(arr) = v.as_array() {
            if let Some(first) = arr.first() {
                return first.as_i64().ok_or_else(|| {
                    OdooError::InvalidResponse(format!(
                        "Expected id (number) in array from copy, got: {v}"
                    ))
                });
            }
            return Err(OdooError::InvalidResponse(
                "copy returned empty array".to_string(),
            ));
        }

        serde_json::from_value(v.clone()).map_err(|e| {
            OdooError::InvalidResponse(format!("Expected id from copy: {e}. Got: {v}"))
        })
    }

    /// onchange - Simulate form onchange behavior
    pub async fn onchange(
        &self,
        model: &str,
        ids: Vec<i64>,
        values: Value,
        field_name: Vec<String>,
        field_onchange: Value,
        context: Option<Value>,
    ) -> OdooResult<Value> {
        let mut body = json!({
            "ids": ids,
            "values": values,
            "field_names": field_name,
            "fields_spec": field_onchange
        });
        if let Some(ctx) = context {
            body["context"] = ctx;
        }
        self.post_json2_raw(model, "onchange", body, RetryMode::Safe)
            .await
    }

    pub async fn health_probe(&self) -> OdooResult<()> {
        // res.users: readable by any internal user; ir.model needs Access Rights, so the probe failed for non-admins
        self.search_count("res.users", Some(json!([])), None)
            .await
            .map(|_| ())
    }

    /// Health check: perform a minimal operation to verify Odoo is reachable.
    /// Uses search_count on res.users with empty domain as a cheap probe.
    pub async fn health_check(&self) -> bool {
        self.health_probe().await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn make_config(url: &str, api_key: Option<&str>) -> OdooInstanceConfig {
        OdooInstanceConfig {
            url: url.to_string(),
            db: Some("test_db".to_string()),
            api_key: api_key.map(|s| s.to_string()),
            username: None,
            password: None,
            version: Some("19".to_string()),
            protocol: Default::default(),
            timeout_ms: Some(5000),
            max_retries: Some(2),
            tool_config: None,
            read_only: false,
            tags: Vec::new(),
            aliases: Vec::new(),
            extra: HashMap::new(),
        }
    }

    #[test]
    fn test_client_new_success() {
        let cfg = make_config("http://localhost:8069", Some("test_key"));
        let client = OdooHttpClient::new(&cfg);
        assert!(client.is_ok());
    }

    #[test]
    fn test_client_new_invalid_url() {
        let cfg = make_config("not a valid url", Some("test_key"));
        let client = OdooHttpClient::new(&cfg);
        assert!(client.is_err());
    }

    #[test]
    fn test_client_new_missing_api_key() {
        let cfg = make_config("http://localhost:8069", None);
        let client = OdooHttpClient::new(&cfg);
        assert!(client.is_err());
    }

    #[test]
    fn test_client_normalizes_url() {
        let cfg = make_config("http://localhost:8069/some/path?query=1", Some("key"));
        let client = OdooHttpClient::new(&cfg).unwrap();
        // The base_url should be normalized without path/query
        assert_eq!(client.base_url.path(), "/");
        assert!(client.base_url.query().is_none());
    }

    #[test]
    fn test_client_endpoint_format() {
        let cfg = make_config("http://localhost:8069", Some("key"));
        let client = OdooHttpClient::new(&cfg).unwrap();
        let endpoint = client.endpoint("res.partner", "search").unwrap();
        assert_eq!(endpoint.path(), "/json/2/res.partner/search");
    }

    #[test]
    fn test_client_stores_db() {
        let cfg = OdooInstanceConfig {
            url: "http://localhost:8069".to_string(),
            db: Some("my_database".to_string()),
            api_key: Some("test_key".to_string()),
            username: None,
            password: None,
            version: None,
            protocol: Default::default(),
            timeout_ms: None,
            max_retries: None,
            tool_config: None,
            read_only: false,
            tags: Vec::new(),
            aliases: Vec::new(),
            extra: HashMap::new(),
        };
        let client = OdooHttpClient::new(&cfg).unwrap();
        assert_eq!(client.db, Some("my_database".to_string()));
    }

    #[test]
    fn test_client_stores_api_key() {
        let cfg = make_config("http://localhost:8069", Some("my_secret_key"));
        let client = OdooHttpClient::new(&cfg).unwrap();
        assert_eq!(client.api_key, "my_secret_key");
    }

    #[test]
    fn test_client_default_max_retries() {
        let cfg = OdooInstanceConfig {
            url: "http://localhost:8069".to_string(),
            db: None,
            api_key: Some("key".to_string()),
            username: None,
            password: None,
            version: None,
            protocol: Default::default(),
            timeout_ms: None,
            max_retries: None,
            tool_config: None,
            read_only: false,
            tags: Vec::new(),
            aliases: Vec::new(),
            extra: HashMap::new(),
        };
        let client = OdooHttpClient::new(&cfg).unwrap();
        assert_eq!(client.max_retries, 3); // default
    }

    #[test]
    fn test_client_custom_max_retries() {
        let cfg = make_config("http://localhost:8069", Some("key"));
        let client = OdooHttpClient::new(&cfg).unwrap();
        assert_eq!(client.max_retries, 2); // from config
    }

    #[test]
    fn test_build_api_error_preserves_detailed_server_message() {
        let cfg = make_config("http://localhost:8069", Some("key"));
        let client = OdooHttpClient::new(&cfg).unwrap();
        let url = client.endpoint("res.partner", "search").unwrap();
        let error = client.build_api_error(
            reqwest::StatusCode::UNAUTHORIZED,
            &url,
            r#"{"message":"Access denied","name":"odoo.exceptions.AccessDenied"}"#,
        );

        match error {
            OdooError::Api {
                status,
                message,
                body,
            } => {
                assert_eq!(status, 401);
                assert!(message.starts_with("Access denied. "));
                assert!(message.contains("\"rpc\" scope"));
                assert_eq!(
                    body.and_then(|value| value.name),
                    Some("odoo.exceptions.AccessDenied".to_string())
                );
            }
            other => panic!("expected API error, got {other:?}"),
        }
    }

    #[test]
    fn test_empty_json2_error_mentions_db_mismatch_hint_for_404() {
        let cfg = make_config("http://localhost:8069", Some("key"));
        let client = OdooHttpClient::new(&cfg).unwrap();
        let url = client.endpoint("ir.model", "search_count").unwrap();
        let error = client.build_api_error(reqwest::StatusCode::NOT_FOUND, &url, "");

        match error {
            OdooError::Api {
                status,
                message,
                body,
            } => {
                assert_eq!(status, 404);
                assert!(body.is_none());
                assert!(message.contains("/json/2/ir.model/search_count"));
                assert!(message.contains("database 'test_db'"));
                assert!(message.contains("does not exactly match the database name"));
            }
            other => panic!("expected API error, got {other:?}"),
        }
    }

    #[test]
    fn test_empty_json2_error_without_db_still_mentions_endpoint() {
        let cfg = OdooInstanceConfig {
            url: "http://localhost:8069".to_string(),
            db: None,
            api_key: Some("key".to_string()),
            username: None,
            password: None,
            version: Some("19".to_string()),
            protocol: Default::default(),
            timeout_ms: Some(5000),
            max_retries: Some(2),
            tool_config: None,
            read_only: false,
            tags: Vec::new(),
            aliases: Vec::new(),
            extra: HashMap::new(),
        };
        let client = OdooHttpClient::new(&cfg).unwrap();
        let url = client.endpoint("ir.model", "search_count").unwrap();
        let error = client.build_api_error(reqwest::StatusCode::BAD_GATEWAY, &url, "");

        match error {
            OdooError::Api {
                status,
                message,
                body,
            } => {
                assert_eq!(status, 502);
                assert!(body.is_none());
                assert!(message.contains("HTTP 502"));
                assert!(message.contains("/json/2/ir.model/search_count"));
                assert!(!message.contains("database '"));
            }
            other => panic!("expected API error, got {other:?}"),
        }
    }
}
