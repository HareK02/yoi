//! Nonindexable Session originals. Publication and execution both use the live reader;
//! neither an observed Object nor a retained handler keeps attachment access alive.

use crate::{
    file_operation::{self, Contract},
    wip::{
        WipCallContext, WipMountError, WipMountRegistry, WipOperationError, WipOperationHandler,
        WipOperationOutput, WipProjection, WipProjectionKind, WipPublication, WipSubtreeMount,
        WipSubtreeProvider, contextual_reference,
    },
};
use async_trait::async_trait;
use std::{collections::BTreeMap, sync::Arc};
use tools::attachment::{AttachmentReadError, AttachmentReader};
use wip_protocol::{
    Documentation, INTERFACE_FORMAT_V1, InterfaceDescriptor, Object, ProtocolError,
    ProtocolErrorCode, Value,
};

const ROOT: &str = "/input-attachments";

pub(crate) fn mount(
    registry: &mut WipMountRegistry,
    service: AttachmentReader,
) -> Result<(), WipMountError> {
    registry.allocate_namespace("attachments", "input-attachments")?;
    registry.mount(root())?;
    registry.mount_subtree(WipSubtreeMount {
        root: ROOT.into(),
        provider: Arc::new(Provider { service }),
    })
}

fn root() -> WipProjection {
    let interface = contextual_reference("yoi.attachments/namespace/v1", ROOT);
    WipProjection {
        route: ROOT.into(),
        capability: "attachments:read".into(),
        kind: WipProjectionKind::Native,
        object: Object {
            name: "input-attachments".into(),
            documentation: Documentation {
                summary: "Session input originals addressed by UUID; contents are not indexed"
                    .into(),
                details: String::new(),
            },
            interfaces: vec![interface.clone()],
            r#ref: None,
            validator: None,
        },
        interface,
        descriptor: InterfaceDescriptor {
            format: INTERFACE_FORMAT_V1.into(),
            documentation: Default::default(),
            types: vec![],
            operations: vec![],
        },
        interface_validator: None,
        handler: Arc::new(Namespace),
    }
}

struct Namespace;
#[async_trait]
impl WipOperationHandler for Namespace {
    fn operation_available(&self, _: &str) -> bool {
        false
    }

    async fn call(
        &self,
        _: &str,
        _: &BTreeMap<String, Value>,
        _: WipCallContext,
    ) -> Result<WipOperationOutput, WipOperationError> {
        Err(fail(
            ProtocolErrorCode::OperationNotFound,
            "attachment namespace has no operations",
        ))
    }
}

fn attachment_id(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/input-attachments/")?;
    (uuid::Uuid::parse_str(id).ok()?.to_string() == id).then_some(id)
}

struct Provider {
    service: AttachmentReader,
}
#[async_trait]
impl WipSubtreeProvider for Provider {
    async fn publication(&self, path: &str) -> Result<Option<WipPublication>, ProtocolError> {
        if path == ROOT {
            return Ok(Some(WipPublication::self_scoped(root())?));
        }
        let Some(id) = attachment_id(path) else {
            return Ok(None);
        };
        // The service owns current input membership, authorization and source bounds.
        // Do not retain these bytes or infer access from the UUID alone.
        let media_type = match self.service.read(id) {
            Ok(content) => content.media_type,
            Err(AttachmentReadError::NotReferenced | AttachmentReadError::Missing) => {
                return Ok(None);
            }
            Err(error) => return Err(read_error(error)),
        };
        let primary = Contract::ReadBytes;
        let mut projection = WipProjection {
            route: path.into(),
            capability: "attachments:read".into(),
            kind: WipProjectionKind::Native,
            object: Object {
                name: id.into(),
                documentation: Documentation {
                    summary: "Read-only Session original; line/search operations use UTF-8 or page-labelled embedded PDF text"
                        .into(),
                    details: "Direct originals decode at most 10 MiB; response windows do not bound whole-original allocation. PDF extraction: 2 MiB source, 1 MiB extracted text, page labels, no OCR/native document input, no hard parser heap/time ceiling.".into(),
                },
                interfaces: vec![primary.reference()],
                r#ref: None,
                validator: None,
            },
            interface: primary.reference(),
            descriptor: primary.descriptor(),
            interface_validator: Some(primary.validator()),
            handler: Arc::new(File {
                service: self.service.clone(),
                id: id.into(),
            }),
        };
        let mut contracts = vec![Contract::ReadBytes];
        if media_type.starts_with("text/")
            || matches!(media_type.as_str(), "application/json" | "application/pdf")
        {
            contracts.extend([Contract::ReadLines, Contract::SearchText]);
        }
        file_operation::expose(&mut projection, contracts);
        Ok(Some(WipPublication {
            projection,
            scope: None,
        }))
    }

    async fn children(&self, _: &str) -> Result<Vec<String>, ProtocolError> {
        Ok(vec![])
    }
}

struct File {
    service: AttachmentReader,
    id: String,
}
#[async_trait]
impl WipOperationHandler for File {
    fn operation_available(&self, op: &str) -> bool {
        matches!(op, "read_bytes" | "read_lines" | "search_text")
    }

    async fn call(
        &self,
        op: &str,
        args: &BTreeMap<String, Value>,
        _: WipCallContext,
    ) -> Result<WipOperationOutput, WipOperationError> {
        if !self.operation_available(op) {
            return Err(fail(
                ProtocolErrorCode::OperationNotFound,
                "unknown attachment operation",
            ));
        }
        let result = if op == "read_bytes" {
            let (offset, limit) = file_operation::byte_range(args)?;
            let content = self
                .service
                .read(&self.id)
                .map_err(|error| WipOperationError::Protocol(read_error(error)))?;
            if offset > content.bytes.len() as u64 {
                return Err(fail(
                    ProtocolErrorCode::InvalidArguments,
                    "byte offset exceeds attachment length",
                ));
            }
            let start = offset as usize;
            let end = start.saturating_add(limit).min(content.bytes.len());
            file_operation::bytes_result(
                args,
                &content.bytes[start..end],
                end == content.bytes.len(),
            )?
        } else {
            file_operation::window(args, op == "search_text")?;
            let text =
                tools::attachment::read_attachment_text(self.service.clone(), self.id.clone())
                    .await
                    .map_err(|error| WipOperationError::Protocol(read_error(error)))?;
            file_operation::text_result(op, args, &text)?
        };
        Ok(WipOperationOutput::native(result))
    }
}

fn fail(code: ProtocolErrorCode, message: &str) -> WipOperationError {
    WipOperationError::Protocol(ProtocolError {
        code,
        message: message.into(),
    })
}

fn read_error(error: AttachmentReadError) -> ProtocolError {
    // Owner diagnostics can contain storage paths or authority internals. Only typed
    // categories cross this boundary; in particular, permission failures never fall back.
    let (code, message) = match error {
        AttachmentReadError::PermissionDenied(_) => (
            ProtocolErrorCode::PermissionDenied,
            "attachment read permission denied",
        ),
        AttachmentReadError::NotReferenced => (
            ProtocolErrorCode::NotFound,
            "attachment is not referenced by the current Session input",
        ),
        AttachmentReadError::Missing => (
            ProtocolErrorCode::NotFound,
            "attachment original is missing",
        ),
        AttachmentReadError::Corrupt => (
            ProtocolErrorCode::Internal,
            "attachment original failed its integrity or UTF-8 check",
        ),
        AttachmentReadError::PdfSourceTooLarge | AttachmentReadError::PdfTextTooLarge => {
            return ProtocolError {
                code: ProtocolErrorCode::ResourceLimitExceeded,
                message: error.to_string(),
            };
        }
        AttachmentReadError::PdfExtraction(_) | AttachmentReadError::NoReadableText => {
            return ProtocolError {
                code: ProtocolErrorCode::InvalidArguments,
                message: error.to_string(),
            };
        }
        AttachmentReadError::ReadTaskFailed => {
            return ProtocolError {
                code: ProtocolErrorCode::Internal,
                message: error.to_string(),
            };
        }
        AttachmentReadError::TooLarge => (
            ProtocolErrorCode::ResourceLimitExceeded,
            "attachment source or converted content exceeds its size limit",
        ),
        AttachmentReadError::Unavailable(_) => (
            ProtocolErrorCode::Internal,
            "attachment storage is unavailable",
        ),
        AttachmentReadError::Unsupported(_) => (
            ProtocolErrorCode::InvalidArguments,
            "attachment has no supported readable text (PDF extraction is embedded text only, not OCR); use ViewImage for supported images",
        ),
    };
    ProtocolError {
        code,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    //! Component tests connect the production WIP Client/Host and common contracts to an
    //! in-memory reader boundary. They do not exercise Session storage or real authorization.
    use super::*;
    use crate::wip::WipRuntime;
    use agen::tool::{ToolError, ToolOutput};
    use serde_json::{Value as Json, json};
    use std::sync::Mutex;
    use tools::attachment::{AttachmentContent, AttachmentReadService};

    const ID: &str = "019425fa-6370-7000-8000-000000000001";
    const PATH: &str = "/input-attachments/019425fa-6370-7000-8000-000000000001";

    struct Reader(Mutex<Result<(String, Vec<u8>), AttachmentReadError>>);
    impl AttachmentReadService for Reader {
        fn read(&self, id: &str) -> Result<AttachmentContent, AttachmentReadError> {
            if id != ID {
                return Err(AttachmentReadError::NotReferenced);
            }
            match &*self.0.lock().unwrap() {
                Ok((media_type, bytes)) => Ok(AttachmentContent {
                    media_type: media_type.clone(),
                    bytes: bytes.clone(),
                }),
                Err(AttachmentReadError::NotReferenced) => Err(AttachmentReadError::NotReferenced),
                Err(AttachmentReadError::PermissionDenied(reason)) => {
                    Err(AttachmentReadError::PermissionDenied(reason.clone()))
                }
                _ => unreachable!("fixture uses only membership and permission failures"),
            }
        }
    }
    impl Reader {
        fn new(media_type: &str, bytes: &[u8]) -> Arc<Self> {
            Arc::new(Self(Mutex::new(Ok((media_type.into(), bytes.into())))))
        }
    }
    fn runtime(reader: Arc<Reader>) -> WipRuntime {
        let mut registry = WipMountRegistry::new();
        mount(&mut registry, reader).unwrap();
        WipRuntime::from_mounts(registry, "attachment-component-test".into()).unwrap()
    }
    fn value(output: ToolOutput) -> Json {
        serde_json::from_str(&output.content.unwrap()).unwrap()
    }
    async fn invoke(
        runtime: &WipRuntime,
        contract: Contract,
        args: Json,
    ) -> Result<Json, ToolError> {
        runtime
            .invoke(
                PATH.into(),
                contract.reference(),
                contract.operation().into(),
                args,
                Default::default(),
            )
            .await
            .map(value)
    }

    #[tokio::test]
    async fn attachment_entries_use_common_byte_line_and_search_contracts() {
        let reader = Reader::new("text/plain", "first\n雪 needle\nlast\n".as_bytes());
        let runtime = runtime(reader);
        runtime.inspect(PATH.into(), false).await.unwrap();
        let lines = invoke(&runtime, Contract::ReadLines, json!({"offset":1,"limit":1}))
            .await
            .unwrap();
        assert!(lines["content"].as_str().unwrap().contains("雪 needle"));
        assert_eq!(lines["next_offset"], 2);
        assert_eq!(lines["truncated"], true);
        let search = invoke(
            &runtime,
            Contract::SearchText,
            json!({"pattern":"needle","limit":2}),
        )
        .await
        .unwrap();
        assert_eq!(search["matches"][0]["line"], 2);
        assert_eq!(search["next_offset"], 2);
        assert_eq!(search["truncated"], true);
        let bytes = invoke(&runtime, Contract::ReadBytes, json!({"offset":6,"limit":3}))
            .await
            .unwrap();
        assert_eq!(bytes["encoding"], "base64");
        assert_eq!(bytes["data"], "6Zuq");
        assert_eq!(bytes["next_offset"], 9);
        assert_eq!(bytes["eof"], false);
        assert!(
            invoke(&runtime, Contract::ReadBytes, json!({"offset":999}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn observed_entries_and_retained_handlers_recheck_live_reader() {
        let reader = Reader::new("text/plain", b"original\n");
        let runtime = runtime(reader.clone());
        let provider = Provider {
            service: reader.clone(),
        };
        let mut projection = provider
            .publication(PATH)
            .await
            .unwrap()
            .unwrap()
            .projection;
        file_operation::select(&mut projection, &Contract::ReadLines.reference());
        runtime.inspect(PATH.into(), false).await.unwrap();
        *reader.0.lock().unwrap() = Ok(("text/plain".into(), b"current\n".into()));
        let current = invoke(&runtime, Contract::ReadLines, json!({}))
            .await
            .unwrap();
        assert!(current["content"].as_str().unwrap().contains("current"));
        *reader.0.lock().unwrap() = Err(AttachmentReadError::PermissionDenied(
            "/secret/store".into(),
        ));
        let error = projection
            .handler
            .call(
                "read",
                &BTreeMap::new(),
                WipCallContext {
                    execution: Default::default(),
                    security_context: "attachment-component-test".into(),
                    result_namespaces: Default::default(),
                },
            )
            .await;
        assert!(matches!(error, Err(WipOperationError::Protocol(e))
            if e.code == ProtocolErrorCode::PermissionDenied && !e.message.contains("/secret")));
        let error = invoke(&runtime, Contract::ReadLines, json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("/secret"));
        *reader.0.lock().unwrap() = Err(AttachmentReadError::NotReferenced);
        assert!(provider.publication(PATH).await.unwrap().is_none());
        assert!(
            invoke(&runtime, Contract::ReadBytes, json!({}))
                .await
                .is_err()
        );
    }

    #[test]
    fn pdf_diagnostics_keep_the_stage_and_limit_in_the_protocol() {
        use ProtocolErrorCode::{InvalidArguments, ResourceLimitExceeded};
        use tools::attachment::{AttachmentReadError as E, PdfExtractionError};
        for (error, code, detail) in [
            (E::PdfSourceTooLarge, ResourceLimitExceeded, "2 MiB"),
            (E::PdfTextTooLarge, ResourceLimitExceeded, "1 MiB"),
            (E::NoReadableText, InvalidArguments, "not OCRed"),
            (
                E::PdfExtraction(PdfExtractionError::Load),
                InvalidArguments,
                "extraction failed",
            ),
        ] {
            let result = read_error(error);
            assert_eq!(result.code, code);
            assert!(result.message.contains(detail));
        }
    }

    #[tokio::test]
    async fn binary_and_malformed_pdf_do_not_become_text() {
        for (media_type, bytes) in [
            ("application/octet-stream", vec![0xff, 0, 1]),
            ("application/pdf", b"%PDF-1.7\n".to_vec()),
            ("text/plain", vec![0xff]),
        ] {
            let runtime = runtime(Reader::new(media_type, &bytes));
            assert!(
                invoke(&runtime, Contract::ReadBytes, json!({}))
                    .await
                    .is_ok()
            );
            assert!(
                invoke(&runtime, Contract::ReadLines, json!({}))
                    .await
                    .is_err()
            );
            assert!(
                invoke(&runtime, Contract::SearchText, json!({"pattern":"PDF"}))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn namespace_is_nonindexing_and_routes_require_one_canonical_uuid() {
        let provider = Provider {
            service: Reader::new("text/plain", b"body"),
        };
        assert!(provider.children(ROOT).await.unwrap().is_empty());
        let root = provider.publication(ROOT).await.unwrap().unwrap();
        assert!(root.projection.descriptor.operations.is_empty());
        for path in [
            "/input-attachments/not-a-uuid",
            "/input-attachments/019425fa637070008000000000000001",
            "/input-attachments/019425FA-6370-7000-8000-000000000001",
            "/input-attachments/019425fa-6370-7000-8000-000000000001/child",
            "/input-attachments/../secrets",
        ] {
            assert!(
                provider.publication(path).await.unwrap().is_none(),
                "{path}"
            );
        }
    }
}
