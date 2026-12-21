use std::time::Duration;

use reqwest::Client;

use crate::attachments::AttachmentStore;
use crate::protocol::{AttachmentKind, AttachmentRef};

pub(crate) fn build_http_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

pub(crate) fn trim_base_url(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_string()
}

pub(crate) fn load_image_base64_parts(
    attachments: &[AttachmentRef],
    store: Option<&AttachmentStore>,
) -> Vec<(String, String)> {
    let Some(store) = store else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for att in attachments {
        if att.kind != AttachmentKind::Image {
            continue;
        }
        if let Ok((meta, b64)) = store.load_base64(&att.id) {
            out.push((meta.mime_type, b64));
        }
    }
    out
}

pub(crate) async fn read_error_body(resp: reqwest::Response) -> String {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let snippet: String = body.chars().take(600).collect();
    format!("HTTP {status}: {snippet}")
}
