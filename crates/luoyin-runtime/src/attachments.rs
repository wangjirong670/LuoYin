use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::protocol::{AttachmentKind, AttachmentRef};

/// Maximum attachment payload accepted by the observation-domain store (16 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum AttachmentError {
    #[error("附件大小超限（{size} > {MAX_ATTACHMENT_BYTES} 字节）")]
    TooLarge { size: usize },

    #[error("附件 '{0}' 不存在")]
    NotFound(String),

    #[error("非法附件 ID '{0}'")]
    InvalidId(String),

    #[error("附件 IO 错误: {0}")]
    Io(#[from] std::io::Error),
}

/// Out-of-repo observation-domain attachment store under `<data_dir>/attachments/`.
///
/// Observation-vs-verification invariant: attachments stored or inspected here are strictly
/// observational inputs for the model and NEVER grant deterministic `PASS` verification.
#[derive(Debug, Clone)]
pub struct AttachmentStore {
    root_dir: PathBuf,
}

impl AttachmentStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            root_dir: data_dir.as_ref().join("attachments"),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Persist raw bytes out-of-repo and return a lightweight `AttachmentRef`.
    pub fn save_bytes(
        &self,
        filename: &str,
        mime_type: Option<&str>,
        bytes: &[u8],
    ) -> Result<AttachmentRef, AttachmentError> {
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(AttachmentError::TooLarge { size: bytes.len() });
        }
        fs::create_dir_all(&self.root_dir)?;

        let clean_name = sanitize_filename(filename);
        let mime = mime_type
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| guess_mime_from_filename(&clean_name).to_string());
        let kind = if mime.starts_with("image/") {
            AttachmentKind::Image
        } else {
            AttachmentKind::File
        };

        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let sha256 = format!("{:x}", hasher.finalize());

        let id = Uuid::new_v4().hyphenated().to_string();
        let data_path = self.data_path(&id);
        let meta_path = self.meta_path(&id);

        let att = AttachmentRef {
            id: id.clone(),
            filename: clean_name,
            mime_type: mime,
            sha256,
            bytes: bytes.len() as u64,
            kind,
        };
        fs::write(&data_path, bytes)?;
        let meta_bytes = serde_json::to_vec_pretty(&att).map_err(std::io::Error::other)?;
        fs::write(&meta_path, meta_bytes)?;
        Ok(att)
    }

    /// Load raw bytes and metadata for an attachment ID.
    pub fn load_bytes(&self, id: &str) -> Result<(AttachmentRef, Vec<u8>), AttachmentError> {
        validate_attachment_id(id)?;
        let meta_path = self.meta_path(id);
        let data_path = self.data_path(id);
        if !meta_path.is_file() || !data_path.is_file() {
            return Err(AttachmentError::NotFound(id.to_string()));
        }
        let meta_raw = fs::read(&meta_path)?;
        let att: AttachmentRef = serde_json::from_slice(&meta_raw)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let bytes = fs::read(&data_path)?;
        Ok((att, bytes))
    }

    /// Encode an image attachment as base64 for multimodal LLM requests.
    pub fn load_base64(&self, id: &str) -> Result<(AttachmentRef, String), AttachmentError> {
        let (att, bytes) = self.load_bytes(id)?;
        Ok((att, encode_base64(&bytes)))
    }

    fn data_path(&self, id: &str) -> PathBuf {
        self.root_dir.join(format!("{id}.bin"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.root_dir.join(format!("{id}.meta.json"))
    }
}

fn validate_attachment_id(id: &str) -> Result<(), AttachmentError> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(AttachmentError::InvalidId(id.to_string()));
    }
    Ok(())
}

fn sanitize_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin")
        .trim();
    if base.is_empty() {
        "attachment.bin".to_string()
    } else {
        base.to_string()
    }
}

pub fn guess_mime_from_filename(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "txt" | "log" | "md" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// Zero-dependency RFC 4648 standard Base64 encoder.
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64_and_round_trips_attachment_store() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"luoyin"), "bHVveWlu");

        let dir = std::env::temp_dir().join(format!("luoyin-att-{}", Uuid::new_v4()));
        let store = AttachmentStore::new(&dir);
        let att = store.save_bytes("scan.png", None, b"fake-png-bytes").unwrap();
        assert_eq!(att.kind, AttachmentKind::Image);
        assert_eq!(att.mime_type, "image/png");
        let (loaded_att, b64) = store.load_base64(&att.id).unwrap();
        assert_eq!(loaded_att, att);
        assert_eq!(b64, encode_base64(b"fake-png-bytes"));
        let _ = fs::remove_dir_all(&dir);
    }
}
