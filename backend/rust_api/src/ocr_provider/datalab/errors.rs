use std::error::Error;
use std::fmt;

use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::Value;

use crate::ocr_provider::types::{OcrErrorCategory, OcrProviderErrorInfo};

#[derive(Debug, Clone)]
pub struct DatalabProviderError {
    stage: &'static str,
    detail: String,
    info: OcrProviderErrorInfo,
}

impl DatalabProviderError {
    pub fn request_failed(
        stage: &'static str,
        err: &reqwest::Error,
        trace_id: Option<&str>,
    ) -> Self {
        if let Some(status) = err.status() {
            return Self::http_status(stage, status, &err.to_string(), trace_id, None);
        }
        let category = if err.is_timeout() {
            OcrErrorCategory::RemoteReadTimeout
        } else {
            OcrErrorCategory::ServiceUnavailable
        };
        Self::new(
            stage,
            category,
            err.to_string(),
            trace_id,
            None,
            None,
            Some("请检查 Datalab 服务可达性、网络连通性和超时配置"),
        )
    }

    pub fn http_status(
        stage: &'static str,
        status: StatusCode,
        body_excerpt: &str,
        trace_id: Option<&str>,
        detail: Option<&str>,
    ) -> Self {
        let parsed_error = parse_datalab_error_body(body_excerpt);
        let provider_code = parsed_error
            .as_ref()
            .and_then(|error| error.code())
            .or_else(|| Some(status.as_u16().to_string()));
        let provider_message = parsed_error
            .as_ref()
            .and_then(|error| error.message())
            .or_else(|| sanitize_body_excerpt(body_excerpt));
        let category = match status {
            StatusCode::UNAUTHORIZED => OcrErrorCategory::Unauthorized,
            StatusCode::FORBIDDEN => OcrErrorCategory::PermissionDenied,
            StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => {
                OcrErrorCategory::RemoteReadTimeout
            }
            StatusCode::BAD_REQUEST
            | StatusCode::UNPROCESSABLE_ENTITY
            | StatusCode::METHOD_NOT_ALLOWED => OcrErrorCategory::InvalidRequest,
            StatusCode::TOO_MANY_REQUESTS => OcrErrorCategory::QueueFull,
            StatusCode::PAYLOAD_TOO_LARGE => OcrErrorCategory::FileTooLarge,
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::BAD_GATEWAY => {
                OcrErrorCategory::ServiceUnavailable
            }
            _ if status.is_server_error() => OcrErrorCategory::ServiceUnavailable,
            _ => OcrErrorCategory::HttpStatus,
        };
        Self::new(
            stage,
            category,
            detail.unwrap_or("Datalab HTTP 请求失败").to_string(),
            trace_id,
            provider_code,
            provider_message,
            Some("请检查 Datalab API 地址、Token、额度和服务状态"),
        )
        .with_http_status(status.as_u16())
    }

    pub fn provider_error(
        stage: &'static str,
        provider_code: Option<String>,
        provider_message: impl Into<String>,
        trace_id: Option<&str>,
    ) -> Self {
        let provider_code = provider_code.filter(|value| !value.trim().is_empty());
        let category = provider_code
            .as_deref()
            .and_then(category_for_provider_code)
            .unwrap_or(OcrErrorCategory::ProviderFailed);
        Self::new(
            stage,
            category,
            "Datalab provider 返回失败".to_string(),
            trace_id,
            provider_code,
            Some(provider_message.into()),
            Some("请结合 Datalab provider_message 和 request_id 排查"),
        )
    }

    pub fn invalid_response(stage: &'static str, detail: impl Into<String>) -> Self {
        Self::new(
            stage,
            OcrErrorCategory::InvalidProviderResponse,
            detail.into(),
            None,
            None,
            None,
            Some("请检查 Datalab 返回结构是否包含 request_id/request_check_url/status/json"),
        )
    }

    pub fn provider_failed(provider_message: &str, trace_id: Option<&str>) -> Self {
        Self::new(
            "poll",
            OcrErrorCategory::ProviderFailed,
            "Datalab 任务执行失败".to_string(),
            trace_id,
            None,
            Some(provider_message.trim().to_string()),
            Some("请结合 Datalab provider_message 和 request_id 继续排查"),
        )
    }

    pub fn result_download_failed(detail: impl Into<String>, http_status: Option<u16>) -> Self {
        Self::new(
            "download",
            OcrErrorCategory::ResultDownloadFailed,
            detail.into(),
            None,
            None,
            None,
            Some("请检查 Datalab result_url 是否可访问，或稍后重试"),
        )
        .with_http_status_opt(http_status)
    }

    pub fn poll_timeout(request_id: &str) -> Self {
        Self::new(
            "poll",
            OcrErrorCategory::PollTimeout,
            format!("Timed out waiting for Datalab request {request_id}"),
            None,
            None,
            None,
            Some("请检查 Datalab 任务是否长时间卡住，或适当增大轮询超时时间"),
        )
    }

    pub fn info(&self) -> &OcrProviderErrorInfo {
        &self.info
    }

    pub fn stage_detail(&self) -> String {
        let prefix = match self.stage {
            "submit" => "Datalab 提交失败",
            "poll" => "Datalab 轮询失败",
            "download" => "Datalab 结果下载失败",
            _ => "Datalab provider 失败",
        };
        let message = self
            .info
            .provider_message
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(self.detail.as_str());
        format!("{prefix}: {message}")
    }

    fn new(
        stage: &'static str,
        category: OcrErrorCategory,
        detail: String,
        trace_id: Option<&str>,
        provider_code: Option<String>,
        provider_message: Option<String>,
        operator_hint: Option<&str>,
    ) -> Self {
        Self {
            stage,
            detail,
            info: OcrProviderErrorInfo {
                category,
                provider_code,
                provider_message,
                operator_hint: operator_hint.map(str::to_string),
                trace_id: trace_id
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string),
                http_status: None,
            },
        }
    }

    fn with_http_status(mut self, http_status: u16) -> Self {
        self.info.http_status = Some(http_status);
        self
    }

    fn with_http_status_opt(mut self, http_status: Option<u16>) -> Self {
        self.info.http_status = http_status;
        self
    }
}

impl fmt::Display for DatalabProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.stage_detail())
    }
}

impl Error for DatalabProviderError {}

#[derive(Debug, Deserialize)]
struct DatalabErrorBody {
    #[serde(default)]
    error: Value,
    #[serde(default)]
    errors: Value,
    #[serde(default)]
    detail: Value,
    #[serde(default)]
    message: Value,
    #[serde(default)]
    status: Value,
    #[serde(default)]
    code: Value,
}

impl DatalabErrorBody {
    fn code(&self) -> Option<String> {
        value_to_string(&self.code)
            .or_else(|| value_to_string(&self.status))
            .or_else(|| {
                self.error
                    .as_object()
                    .and_then(|obj| obj.get("code").or_else(|| obj.get("status")))
                    .and_then(value_to_string)
            })
    }

    fn message(&self) -> Option<String> {
        value_to_string(&self.message)
            .or_else(|| value_to_string(&self.detail))
            .or_else(|| value_to_string(&self.error))
            .or_else(|| value_to_string(&self.errors))
    }
}

fn parse_datalab_error_body(body: &str) -> Option<DatalabErrorBody> {
    serde_json::from_str::<DatalabErrorBody>(body).ok()
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.trim().to_string()).filter(|text| !text.is_empty()),
        Value::Number(number) => Some(number.to_string()),
        Value::Object(_) | Value::Array(_) => serde_json::to_string(value)
            .ok()
            .filter(|text| !text.trim().is_empty()),
        _ => None,
    }
}

fn sanitize_body_excerpt(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut text = trimmed.chars().take(500).collect::<String>();
    if trimmed.chars().count() > 500 {
        text.push_str("...");
    }
    Some(text)
}

fn category_for_provider_code(code: &str) -> Option<OcrErrorCategory> {
    match code.trim().to_ascii_lowercase().as_str() {
        "401" | "403" | "unauthorized" | "invalid_api_key" => Some(OcrErrorCategory::Unauthorized),
        "402" | "payment_required" | "quota_exceeded" | "insufficient_credits" => {
            Some(OcrErrorCategory::QuotaExceeded)
        }
        "404" | "not_found" => Some(OcrErrorCategory::TaskNotFound),
        "408" | "timeout" => Some(OcrErrorCategory::RemoteReadTimeout),
        "413" | "file_too_large" => Some(OcrErrorCategory::FileTooLarge),
        "422" | "invalid_request" => Some(OcrErrorCategory::InvalidRequest),
        "429" | "rate_limit" | "rate_limited" => Some(OcrErrorCategory::QueueFull),
        _ => None,
    }
}
