use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use luoyin_runtime::AttachmentRef;
use serde::{Deserialize, Serialize};

use crate::error::DaemonError;
use crate::server::DaemonState;

use super::{api_error, attachment_store, map_daemon_error};

#[derive(Debug, Deserialize, Default)]
pub struct UploadAttachmentQuery {
    #[serde(default)]
    pub filename: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct UploadAttachmentResponse {
    pub ok: bool,
    #[serde(flatten)]
    pub attachment: AttachmentRef,
    pub url: String,
    pub observation_domain: bool,
    pub verification_eligible: bool,
}

/// Upload a raw binary observation-domain attachment (`POST /api/attachments?filename=...`).
pub async fn upload_attachment(
    State(state): State<Arc<DaemonState>>,
    Query(q): Query<UploadAttachmentQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let store = match attachment_store(&state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if body.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            Some("empty_attachment"),
            "附件内容不能为空",
        );
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let filename = q.filename.as_deref().unwrap_or("attachment.bin");

    match store.save_bytes(filename, content_type, &body) {
        Ok(att) => {
            let url = format!("/api/attachments/{}", att.id);
            (
                StatusCode::OK,
                Json(UploadAttachmentResponse {
                    ok: true,
                    attachment: att,
                    url,
                    observation_domain: true,
                    verification_eligible: false,
                }),
            )
                .into_response()
        }
        Err(err) => map_daemon_error(DaemonError::Attachment(err)),
    }
}

/// Serve a stored observation-domain attachment (`GET /api/attachments/{id}`).
pub async fn get_attachment(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let store = match attachment_store(&state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    match store.load_bytes(&id) {
        Ok((att, bytes)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, att.mime_type)],
            bytes,
        )
            .into_response(),
        Err(err) => map_daemon_error(DaemonError::Attachment(err)),
    }
}
