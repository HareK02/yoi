//! Session-owned originals. A service handle is not a read grant: implementations
//! must resolve the live Session/input binding and authorize every use. There is
//! no Workdir dependency, cache, or caller-selected Session identity here.
//!
//! The Session provider caps replay input at 64 MiB and the original at 10 MiB.
//! JSON records (base64 plus 64 KiB metadata) and deserialized strings coexist
//! during decode; a 64 KiB response does not imply a 64 KiB source allocation.
//! PDF conversion shares WebFetch's embedded-text extractor, with 2 MiB source
//! and 1 MiB extracted-text policy caps. These are not parser heap/CPU ceilings:
//! decompressed streams, operations and fonts may allocate more. No OCR, native
//! document payload, persistent extracted copy or unbounded cache is provided.

use agen::tool::ToolError;
use std::sync::Arc;

// Keep parser diagnostics (which may include document data) out of tool and WIP errors.
#[derive(Debug, thiserror::Error)]
pub enum PdfExtractionError {
    #[error("could not load the document")]
    Load,
    #[error("could not decrypt the document without a password")]
    Decrypt,
    #[error("could not extract all pages")]
    Incomplete,
}

#[derive(Debug, thiserror::Error)]
pub enum AttachmentReadError {
    #[error("attachment permission denied: {0}")]
    PermissionDenied(String),
    #[error("attachment is not referenced by the current Session input")]
    NotReferenced,
    #[error("attachment original is missing")]
    Missing,
    #[error("attachment original failed its integrity check")]
    Corrupt,
    #[error("PDF source exceeds the 2 MiB extraction input limit")]
    PdfSourceTooLarge,
    #[error("PDF text extraction failed: {0}")]
    PdfExtraction(#[from] PdfExtractionError),
    #[error("PDF extracted text exceeds the 1 MiB limit including page labels")]
    PdfTextTooLarge,
    #[error("PDF has no readable embedded text; scanned/image-only PDFs are not OCRed")]
    NoReadableText,
    #[error("attachment source or converted content exceeds its size limit")]
    TooLarge,
    #[error("attachment read or content conversion task failed")]
    ReadTaskFailed,
    #[error("attachment storage is unavailable: {0}")]
    Unavailable(String),
    #[error("unsupported attachment content: {0}")]
    Unsupported(String),
}

impl From<AttachmentReadError> for ToolError {
    fn from(error: AttachmentReadError) -> Self {
        ToolError::ExecutionFailed(error.to_string())
    }
}

pub struct AttachmentContent {
    pub media_type: String,
    pub bytes: Vec<u8>,
}
impl AttachmentContent {
    pub fn into_text(self) -> Result<String, AttachmentReadError> {
        if self.media_type == "application/pdf" {
            return crate::web::attachment_pdf_text(&self.bytes);
        }
        if !self.media_type.starts_with("text/") && self.media_type != "application/json" {
            return Err(AttachmentReadError::Unsupported(format!(
                "{} is not UTF-8 text; use ViewImage for supported images",
                self.media_type
            )));
        }
        String::from_utf8(self.bytes).map_err(|_| AttachmentReadError::Corrupt)
    }
}

/// The read is bounded by the provider's source allocation limit, not by the
/// consumer's response window. Future explicit import uses this same boundary.
pub trait AttachmentReadService: Send + Sync {
    fn read(&self, artifact_id: &str) -> Result<AttachmentContent, AttachmentReadError>;
}
pub type AttachmentReader = Arc<dyn AttachmentReadService>;

/// Disk decode and PDF extraction run off the async executor. This bounds neither
/// a parser's heap nor cancellation latency; a bounded source is not a sandbox.
pub async fn read_attachment_text(
    service: AttachmentReader,
    artifact_id: String,
) -> Result<String, AttachmentReadError> {
    tokio::task::spawn_blocking(move || service.read(&artifact_id)?.into_text())
        .await
        .map_err(|_| AttachmentReadError::ReadTaskFailed)?
}
