use std::future::Future;
use std::path::Path;
use std::result::Result as StdResult;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use reqwest::{multipart, Client, Response};
use serde_json::{json, Value};

use crate::config::DatalabRuntimeConfig;
use crate::ocr_provider::datalab::errors::DatalabProviderError;
use crate::ocr_provider::types::OcrProviderCapabilities;

const API_KEY_HEADER: &str = "X-API-Key";

#[derive(Debug, Clone)]
pub struct DatalabClient {
    pub base_url: String,
    pub token: String,
    http: Client,
    runtime: DatalabRuntimeConfig,
}

#[derive(Debug, Clone)]
pub struct DatalabSubmitted {
    pub request_id: String,
    pub request_check_url: String,
}

#[derive(Debug, Clone)]
pub struct DatalabPollResult {
    pub request_id: String,
    pub status: String,
    pub payload: Value,
    pub provider_message: Option<String>,
    pub current_pages: Option<i64>,
    pub total_pages: Option<i64>,
}

impl DatalabClient {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self::with_runtime(base_url, token, DatalabRuntimeConfig::from_env())
    }

    pub fn with_runtime(
        base_url: impl Into<String>,
        token: impl Into<String>,
        runtime: DatalabRuntimeConfig,
    ) -> Self {
        let base_url = {
            let raw = base_url.into();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                runtime.default_base_url.trim_end_matches('/').to_string()
            } else {
                trimmed.trim_end_matches('/').to_string()
            }
        };
        let http = build_http_client(&runtime);
        Self {
            base_url,
            token: token.into(),
            http,
            runtime,
        }
    }

    pub async fn submit_local_file(
        &self,
        file_path: &Path,
        mode: &str,
        output_format: &str,
    ) -> Result<DatalabSubmitted> {
        let file_name = file_path
            .file_name()
            .and_then(|item| item.to_str())
            .ok_or_else(|| anyhow!("invalid upload filename"))?
            .to_string();
        let file_bytes = tokio::fs::read(file_path)
            .await
            .with_context(|| format!("failed to read upload file {}", file_path.display()))?;
        let url = self.api_url("/convert");
        let mode = normalize_mode(mode);
        let output_format = normalize_output_format(output_format);
        let response = self
            .send_with_retry("submit", move || {
                let file_part = multipart::Part::bytes(file_bytes.clone())
                    .file_name(file_name.clone())
                    .mime_str("application/pdf")
                    .expect("static mime type");
                let form = self
                    .base_convert_form(&mode, &output_format)
                    .part("file", file_part);
                self.http
                    .post(&url)
                    .timeout(Duration::from_secs(self.runtime.upload_timeout_secs))
                    .header(API_KEY_HEADER, self.token.trim())
                    .multipart(form)
                    .send()
            })
            .await?;
        let payload = parse_json_response_value("submit", response).await?;
        self.parse_submission(payload)
    }

    pub async fn submit_remote_url(
        &self,
        source_url: &str,
        page_ranges: &str,
        mode: &str,
        output_format: &str,
    ) -> Result<DatalabSubmitted> {
        let url = self.api_url("/convert");
        let mode = normalize_mode(mode);
        let output_format = normalize_output_format(output_format);
        let page_range = convert_one_based_page_ranges_to_datalab(page_ranges);
        let response = self
            .send_with_retry("submit", || {
                let mut form = self
                    .base_convert_form(&mode, &output_format)
                    .text("file_url", source_url.to_string());
                if let Some(page_range) = page_range.as_ref() {
                    form = form.text("page_range", page_range.clone());
                }
                self.http
                    .post(&url)
                    .header(API_KEY_HEADER, self.token.trim())
                    .multipart(form)
                    .send()
            })
            .await?;
        let payload = parse_json_response_value("submit", response).await?;
        self.parse_submission(payload)
    }

    pub async fn poll_result(&self, submitted: &DatalabSubmitted) -> Result<DatalabPollResult> {
        let url = self.resolve_url(&submitted.request_check_url);
        let response = self
            .send_with_retry("poll", || {
                self.http
                    .get(&url)
                    .header(API_KEY_HEADER, self.token.trim())
                    .send()
            })
            .await?;
        let mut payload = parse_json_response_value("poll", response).await?;
        self.hydrate_result_urls(&mut payload).await?;

        if payload
            .get("success")
            .and_then(|value| value.as_bool())
            .is_some_and(|success| !success)
        {
            return Err(anyhow::Error::new(DatalabProviderError::provider_error(
                "poll",
                string_at(&payload, &["error_code", "code", "status"]),
                provider_message(&payload)
                    .unwrap_or_else(|| "Datalab returned success=false".to_string()),
                None,
            )));
        }

        let status = string_at(&payload, &["status", "state"])
            .or_else(|| {
                if payload.get("json").is_some() || payload.get("markdown").is_some() {
                    Some("complete".to_string())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "unknown".to_string());
        Ok(DatalabPollResult {
            request_id: submitted.request_id.clone(),
            status,
            provider_message: provider_message(&payload),
            current_pages: int_at(
                &payload,
                &["processed_pages", "current_pages", "pages_done"],
            ),
            total_pages: int_at(&payload, &["total_pages", "page_count", "pages"]),
            payload,
        })
    }

    fn base_convert_form(&self, mode: &str, output_format: &str) -> multipart::Form {
        multipart::Form::new()
            .text("mode", mode.to_string())
            .text("output_format", output_format.to_string())
            .text("paginate", "false")
            .text("include_markdown_in_chunks", "true")
            .text("disable_image_extraction", "false")
            .text("disable_image_captions", "true")
            .text("max_pages", self.runtime.max_pages.to_string())
    }

    fn parse_submission(&self, payload: Value) -> Result<DatalabSubmitted> {
        if payload
            .get("success")
            .and_then(|value| value.as_bool())
            .is_some_and(|success| !success)
        {
            return Err(anyhow::Error::new(DatalabProviderError::provider_error(
                "submit",
                string_at(&payload, &["error_code", "code", "status"]),
                provider_message(&payload)
                    .unwrap_or_else(|| "Datalab returned success=false".to_string()),
                None,
            )));
        }
        let request_id =
            string_at(&payload, &["request_id", "requestId", "id"]).ok_or_else(|| {
                anyhow::Error::new(DatalabProviderError::invalid_response(
                    "submit",
                    "Datalab submit response missing request_id",
                ))
            })?;
        let request_check_url = string_at(
            &payload,
            &["request_check_url", "requestCheckUrl", "check_url"],
        )
        .unwrap_or_else(|| self.api_url(&format!("/convert/{request_id}")));
        Ok(DatalabSubmitted {
            request_id,
            request_check_url,
        })
    }

    async fn hydrate_result_urls(&self, payload: &mut Value) -> Result<()> {
        if let Some(json_url) = string_at(payload, &["json_url", "jsonUrl"]) {
            if payload.get("json").is_none() {
                let downloaded = self.download_json(&json_url).await?;
                set_object_key(payload, "json", downloaded);
            }
        }
        if let Some(markdown_url) = string_at(payload, &["markdown_url", "markdownUrl"]) {
            if payload.get("markdown").is_none() {
                let downloaded = self.download_text(&markdown_url).await?;
                set_object_key(payload, "markdown", Value::String(downloaded));
            }
        }
        if let Some(result_url) = string_at(payload, &["result_url", "resultUrl"]) {
            if payload.get("json").is_none() && payload.get("markdown").is_none() {
                let downloaded = self.download_json_or_text(&result_url).await?;
                match downloaded {
                    DownloadedResult::Json(value) => merge_result_payload(payload, value),
                    DownloadedResult::Text(text) => {
                        set_object_key(payload, "markdown", Value::String(text))
                    }
                }
            }
        }
        if let Some(json_value) = payload.get("json").cloned() {
            if let Some(url) = json_value.as_str().filter(|value| looks_like_url(value)) {
                let downloaded = self.download_json(url).await?;
                set_object_key(payload, "json", downloaded);
            }
        }
        if let Some(markdown_value) = payload.get("markdown").cloned() {
            if let Some(url) = markdown_value
                .as_str()
                .filter(|value| looks_like_url(value))
            {
                let downloaded = self.download_text(url).await?;
                set_object_key(payload, "markdown", Value::String(downloaded));
            }
        }
        Ok(())
    }

    async fn download_json(&self, url: &str) -> Result<Value> {
        match self.download_json_or_text(url).await? {
            DownloadedResult::Json(value) => Ok(value),
            DownloadedResult::Text(text) => serde_json::from_str::<Value>(&text).map_err(|err| {
                anyhow::Error::new(DatalabProviderError::result_download_failed(
                    format!("Datalab result was not valid JSON: {err}"),
                    None,
                ))
            }),
        }
    }

    async fn download_text(&self, url: &str) -> Result<String> {
        match self.download_json_or_text(url).await? {
            DownloadedResult::Json(value) => Ok(value.to_string()),
            DownloadedResult::Text(text) => Ok(text),
        }
    }

    async fn download_json_or_text(&self, url: &str) -> Result<DownloadedResult> {
        let resolved = self.resolve_url(url);
        let response = self
            .send_with_retry("download", || {
                self.http
                    .get(&resolved)
                    .timeout(Duration::from_secs(self.runtime.download_timeout_secs))
                    .send()
            })
            .await?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| {
            anyhow::Error::new(DatalabProviderError::request_failed("download", &err, None))
        })?;
        let text = String::from_utf8_lossy(&bytes).to_string();
        if !status.is_success() {
            return Err(anyhow::Error::new(
                DatalabProviderError::result_download_failed(
                    format!(
                        "Datalab result download returned HTTP {}: {}",
                        status.as_u16(),
                        text
                    ),
                    Some(status.as_u16()),
                ),
            ));
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            Ok(DownloadedResult::Json(value))
        } else {
            Ok(DownloadedResult::Text(text))
        }
    }

    fn api_url(&self, path: &str) -> String {
        format!(
            "{}{}",
            self.api_base(),
            if path.starts_with('/') {
                path.to_string()
            } else {
                format!("/{path}")
            }
        )
    }

    fn api_base(&self) -> String {
        if self.base_url.ends_with("/api/v1") {
            self.base_url.clone()
        } else {
            format!("{}/api/v1", self.base_url.trim_end_matches('/'))
        }
    }

    fn resolve_url(&self, value: &str) -> String {
        let trimmed = value.trim();
        if looks_like_url(trimmed) {
            trimmed.to_string()
        } else if trimmed.starts_with("/api/v1") {
            format!("{}{}", self.origin_base(), trimmed)
        } else {
            self.api_url(trimmed)
        }
    }

    fn origin_base(&self) -> String {
        self.base_url
            .strip_suffix("/api/v1")
            .unwrap_or(self.base_url.as_str())
            .trim_end_matches('/')
            .to_string()
    }

    async fn send_with_retry<F, Fut>(&self, stage: &'static str, mut action: F) -> Result<Response>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = StdResult<Response, reqwest::Error>>,
    {
        let mut last_error: Option<reqwest::Error> = None;
        for attempt in 1..=self.runtime.request_retry_attempts {
            match action().await {
                Ok(response) => return Ok(response),
                Err(err) => {
                    let retryable = is_retryable_transport_error(&err);
                    last_error = Some(err);
                    if !retryable || attempt >= self.runtime.request_retry_attempts {
                        break;
                    }
                    let delay = Duration::from_millis(
                        self.runtime.request_retry_base_delay_millis * attempt as u64,
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
        let err = last_error.expect("Datalab request retry loop should capture last error");
        Err(anyhow::Error::new(DatalabProviderError::request_failed(
            stage, &err, None,
        )))
    }
}

enum DownloadedResult {
    Json(Value),
    Text(String),
}

fn build_http_client(runtime: &DatalabRuntimeConfig) -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(runtime.request_timeout_secs))
        .timeout(Duration::from_secs(runtime.request_timeout_secs))
        .no_proxy()
        .build()
        .expect("reqwest client")
}

fn is_retryable_transport_error(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_timeout() || err.is_body()
}

fn normalize_mode(mode: &str) -> String {
    let trimmed = mode.trim();
    if trimmed.is_empty() {
        "balanced".to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_output_format(output_format: &str) -> String {
    let trimmed = output_format.trim();
    if trimmed.is_empty() {
        "json,markdown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn string_at(payload: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = payload.get(*key).and_then(value_to_string) {
            return Some(value);
        }
    }
    None
}

fn int_at(payload: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        let Some(value) = payload.get(*key) else {
            continue;
        };
        if let Some(number) = value.as_i64() {
            return Some(number);
        }
        if let Some(number) = value.as_u64().and_then(|item| i64::try_from(item).ok()) {
            return Some(number);
        }
        if let Some(number) = value
            .as_str()
            .and_then(|item| item.trim().parse::<i64>().ok())
        {
            return Some(number);
        }
        if let Some(len) = value
            .as_array()
            .and_then(|items| i64::try_from(items.len()).ok())
        {
            return Some(len);
        }
    }
    None
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.trim().to_string()).filter(|text| !text.is_empty()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Object(_) | Value::Array(_) => serde_json::to_string(value)
            .ok()
            .filter(|text| !text.trim().is_empty()),
        _ => None,
    }
}

fn provider_message(payload: &Value) -> Option<String> {
    string_at(
        payload,
        &[
            "error",
            "errors",
            "error_message",
            "errorMessage",
            "message",
            "detail",
        ],
    )
}

fn set_object_key(payload: &mut Value, key: &str, value: Value) {
    if !payload.is_object() {
        *payload = json!({});
    }
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(key.to_string(), value);
    }
}

fn merge_result_payload(payload: &mut Value, value: Value) {
    match value {
        Value::Object(map) => {
            if let Some(obj) = payload.as_object_mut() {
                for (key, value) in map {
                    obj.entry(key).or_insert(value);
                }
            }
        }
        other => set_object_key(payload, "result", other),
    }
}

fn looks_like_url(value: &str) -> bool {
    let lowered = value.trim().to_ascii_lowercase();
    lowered.starts_with("http://") || lowered.starts_with("https://")
}

fn convert_one_based_page_ranges_to_datalab(page_ranges: &str) -> Option<String> {
    let spec = page_ranges.trim();
    if spec.is_empty() || spec.eq_ignore_ascii_case("all") {
        return None;
    }
    let mut parts = Vec::new();
    for raw_part in spec.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start_raw, end_raw)) = part.split_once('-') {
            let start = start_raw.trim().parse::<i64>().ok()?;
            let end = end_raw.trim().parse::<i64>().ok()?;
            if start <= 0 || end <= 0 || start > end {
                return None;
            }
            parts.push(format!("{}-{}", start - 1, end - 1));
        } else {
            let page = part.parse::<i64>().ok()?;
            if page <= 0 {
                return None;
            }
            parts.push((page - 1).to_string());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

async fn parse_json_response_value(
    stage: &'static str,
    response: reqwest::Response,
) -> Result<Value> {
    let status = response.status();
    let bytes = response.bytes().await.map_err(|err| {
        anyhow::Error::new(DatalabProviderError::request_failed(stage, &err, None))
    })?;
    if !status.is_success() {
        return Err(anyhow::Error::new(DatalabProviderError::http_status(
            stage,
            status,
            &String::from_utf8_lossy(&bytes),
            None,
            None,
        )));
    }
    let envelope = serde_json::from_slice::<Value>(&bytes).with_context(|| {
        format!(
            "failed to parse Datalab JSON: {}",
            String::from_utf8_lossy(&bytes)
        )
    })?;
    Ok(envelope)
}

pub fn capabilities() -> OcrProviderCapabilities {
    OcrProviderCapabilities {
        supports_remote_url_submit: true,
        supports_local_file_upload: true,
        supports_polling: true,
        supports_download_bundle: false,
        supports_extra_formats: false,
        supports_formula_toggle: false,
        supports_table_toggle: false,
    }
}

#[cfg(test)]
mod tests {
    use super::convert_one_based_page_ranges_to_datalab;

    #[test]
    fn converts_one_based_page_ranges_to_datalab_zero_based() {
        assert_eq!(
            convert_one_based_page_ranges_to_datalab("1,3-5"),
            Some("0,2-4".to_string())
        );
        assert_eq!(convert_one_based_page_ranges_to_datalab("all"), None);
    }
}
