use anyhow::Result;
use serde_json::json;
use std::path::Path;

use crate::models::{now_iso, JobRuntimeState};
use crate::ocr_provider::datalab::{
    map_task_status as map_datalab_task_status, DatalabClient, DatalabProviderError,
    DatalabSubmitted,
};
use crate::ocr_provider::{OcrErrorCategory, OcrProviderErrorInfo, OcrTaskHandle};

use super::artifacts::persist_provider_result;
use super::polling::{should_stop_polling, wait_next_poll_or_timeout};
use super::save_ocr_job;
use super::status::update_ocr_job_from_status;
use crate::job_runner::{job_artifacts_mut, ocr_provider_diagnostics_mut, ProcessRuntimeDeps};

pub(super) async fn run_local_ocr_transport_datalab(
    deps: &ProcessRuntimeDeps,
    job: &mut JobRuntimeState,
    client: &DatalabClient,
    upload_path: &Path,
    provider_result_json_path: &Path,
    parent_job_id: Option<&str>,
) -> Result<()> {
    log_datalab_unsupported_options(job);
    let submitted = client
        .submit_local_file(
            upload_path,
            &job.request_payload.ocr.datalab_mode,
            &job.request_payload.ocr.datalab_output_format,
        )
        .await
        .map_err(|err| attach_datalab_runtime_error(job, err, "submit"))?;
    run_datalab_poll_loop(
        deps,
        job,
        client,
        submitted,
        provider_result_json_path,
        parent_job_id,
    )
    .await
}

pub(super) async fn run_remote_ocr_transport_datalab(
    deps: &ProcessRuntimeDeps,
    job: &mut JobRuntimeState,
    client: &DatalabClient,
    provider_result_json_path: &Path,
    parent_job_id: Option<&str>,
) -> Result<()> {
    log_datalab_unsupported_options(job);
    let submitted = client
        .submit_remote_url(
            &job.request_payload.source.source_url,
            &job.request_payload.ocr.page_ranges,
            &job.request_payload.ocr.datalab_mode,
            &job.request_payload.ocr.datalab_output_format,
        )
        .await
        .map_err(|err| attach_datalab_runtime_error(job, err, "submit"))?;
    run_datalab_poll_loop(
        deps,
        job,
        client,
        submitted,
        provider_result_json_path,
        parent_job_id,
    )
    .await
}

async fn run_datalab_poll_loop(
    deps: &ProcessRuntimeDeps,
    job: &mut JobRuntimeState,
    client: &DatalabClient,
    submitted: DatalabSubmitted,
    provider_result_json_path: &Path,
    parent_job_id: Option<&str>,
) -> Result<()> {
    ocr_provider_diagnostics_mut(job).handle.task_id = Some(submitted.request_id.clone());
    job.append_log(&format!("request_id: {}", submitted.request_id));
    job.stage = Some("ocr_processing".to_string());
    job.stage_detail = Some("Datalab 任务已提交，等待解析".to_string());
    job.updated_at = now_iso();
    save_ocr_job(deps, job, parent_job_id).await?;

    let poll_interval = std::cmp::max(job.request_payload.ocr.poll_interval, 1) as u64;
    let timeout_secs = std::cmp::max(job.request_payload.ocr.poll_timeout, 1) as u64;

    let started = std::time::Instant::now();
    loop {
        if should_stop_polling(&deps.canceled_jobs, &job.job_id).await {
            return Ok(());
        }
        let result = client
            .poll_result(&submitted)
            .await
            .map_err(|err| attach_datalab_runtime_error(job, err, "poll"))?;
        job.append_log(&format!(
            "datalab request {}: status={}",
            result.request_id, result.status
        ));
        update_ocr_job_from_status(
            deps,
            job,
            map_datalab_task_status(
                &result.status,
                OcrTaskHandle {
                    batch_id: None,
                    task_id: Some(result.request_id.clone()),
                    file_name: None,
                },
                result.provider_message.clone(),
                None,
            ),
            result.current_pages,
            result.total_pages,
            parent_job_id,
        )
        .await?;

        if is_datalab_success_state(&result.status) {
            let mut payload = result.payload;
            let meta = payload
                .as_object_mut()
                .map(|obj| obj.entry("_meta").or_insert_with(|| json!({})))
                .and_then(|value| value.as_object_mut());
            if let Some(meta) = meta {
                meta.insert("provider".to_string(), json!("datalab"));
                meta.insert("requestId".to_string(), json!(submitted.request_id));
                meta.insert(
                    "requestCheckUrl".to_string(),
                    json!(submitted.request_check_url),
                );
            }
            persist_provider_result(job, provider_result_json_path, &payload).await?;
            return Ok(());
        }
        if is_datalab_failed_state(&result.status) {
            let err = anyhow::Error::new(DatalabProviderError::provider_failed(
                result
                    .provider_message
                    .as_deref()
                    .unwrap_or("Datalab task failed"),
                None,
            ));
            return Err(attach_datalab_runtime_error(job, err, "poll"));
        }
        wait_next_poll_or_timeout(started, timeout_secs, poll_interval, || {
            format!(
                "Timed out waiting for Datalab request {}",
                submitted.request_id
            )
        })
        .await
        .map_err(|_err| {
            let err = anyhow::Error::new(DatalabProviderError::poll_timeout(&submitted.request_id));
            attach_datalab_runtime_error(job, err, "poll")
        })?;
    }
}

fn is_datalab_success_state(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "complete" | "completed" | "done" | "success" | "succeeded"
    )
}

fn is_datalab_failed_state(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "failed" | "failure" | "error" | "canceled" | "cancelled"
    )
}

fn log_datalab_unsupported_options(job: &mut JobRuntimeState) {
    if job.request_payload.ocr.disable_formula {
        job.append_log("datalab provider note: disable_formula is not supported by rust_api transport and will be ignored");
    }
    if job.request_payload.ocr.disable_table {
        job.append_log("datalab provider note: disable_table is not supported by rust_api transport and will be ignored");
    }
    if !job.request_payload.ocr.extra_formats.trim().is_empty() {
        job.append_log("datalab provider note: extra_formats is not supported and will be ignored");
    }
}

fn attach_datalab_runtime_error(
    job: &mut JobRuntimeState,
    err: anyhow::Error,
    stage: &str,
) -> anyhow::Error {
    if let Some(provider_err) = err.downcast_ref::<DatalabProviderError>() {
        apply_datalab_error(
            job,
            provider_err.info().clone(),
            provider_err.stage_detail(),
        );
        return err;
    }
    let info = OcrProviderErrorInfo {
        category: match stage {
            "download" => OcrErrorCategory::ResultDownloadFailed,
            "poll" => OcrErrorCategory::ProviderFailed,
            _ => OcrErrorCategory::Unknown,
        },
        provider_code: None,
        provider_message: Some(err.to_string()),
        operator_hint: Some("请结合 job 日志和 Datalab 任务状态继续排查".to_string()),
        trace_id: job_artifacts_mut(job).provider_trace_id.clone(),
        http_status: None,
    };
    apply_datalab_error(job, info, format!("Datalab {stage} 失败: {}", err));
    err
}

fn apply_datalab_error(
    job: &mut JobRuntimeState,
    info: OcrProviderErrorInfo,
    stage_detail: String,
) {
    if let Some(trace_id) = info.trace_id.clone() {
        job_artifacts_mut(job).provider_trace_id = Some(trace_id);
    }
    ocr_provider_diagnostics_mut(job).last_error = Some(info);
    if !stage_detail.trim().is_empty() {
        job.stage_detail = Some(stage_detail);
    }
}
