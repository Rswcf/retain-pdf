use crate::ocr_provider::types::{OcrProviderKind, OcrTaskHandle, OcrTaskState, OcrTaskStatus};

fn map_state(raw_state: &str) -> OcrTaskState {
    match raw_state.trim().to_ascii_lowercase().as_str() {
        "queued" | "pending" | "received" | "processing" => OcrTaskState::Queued,
        "running" | "converting" | "ocr" | "started" | "in_progress" => OcrTaskState::Running,
        "complete" | "completed" | "done" | "success" | "succeeded" => OcrTaskState::Succeeded,
        "failed" | "failure" | "error" | "canceled" | "cancelled" => OcrTaskState::Failed,
        _ => OcrTaskState::Unknown,
    }
}

fn stage_and_detail(raw_state: &str, state: &OcrTaskState) -> (&'static str, String) {
    match state {
        OcrTaskState::Queued => ("ocr_upload", "Datalab 已接收任务，等待排队".to_string()),
        OcrTaskState::Running => ("ocr_processing", "Datalab 正在解析文件".to_string()),
        OcrTaskState::Succeeded => (
            "ocr_result_ready",
            "Datalab 结果已就绪，准备标准化".to_string(),
        ),
        OcrTaskState::Failed => ("failed", "Datalab 处理失败".to_string()),
        OcrTaskState::WaitingUpload | OcrTaskState::Converting | OcrTaskState::Unknown => (
            "ocr_processing",
            format!("Datalab 状态: {}", raw_state.trim()),
        ),
    }
}

pub fn map_task_status(
    raw_state: &str,
    handle: OcrTaskHandle,
    provider_message: Option<String>,
    trace_id: Option<String>,
) -> OcrTaskStatus {
    let state = map_state(raw_state);
    let (stage, detail) = stage_and_detail(raw_state, &state);
    OcrTaskStatus {
        provider: OcrProviderKind::Datalab,
        handle,
        state,
        raw_state: Some(raw_state.trim().to_string()),
        stage: Some(stage.to_string()),
        detail: Some(detail),
        provider_message,
        trace_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_maps_to_succeeded_ocr_result_ready() {
        let mapped = map_task_status(
            "complete",
            OcrTaskHandle::default(),
            Some("ok".to_string()),
            None,
        );

        assert_eq!(mapped.state, OcrTaskState::Succeeded);
        assert_eq!(mapped.stage.as_deref(), Some("ocr_result_ready"));
    }

    #[test]
    fn error_maps_to_failed() {
        let mapped = map_task_status("error", OcrTaskHandle::default(), None, None);

        assert_eq!(mapped.state, OcrTaskState::Failed);
        assert_eq!(mapped.stage.as_deref(), Some("failed"));
    }
}
