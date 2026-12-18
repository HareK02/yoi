//! Provider-owned, request-time checkout projection entered through current attachments.
//!
//! Worker delegates observation and execution to the live router and WorkdirSession without opening
//! host pathnames. This surface is separate from Repository/Workdir inventory; it neither copies
//! file trees nor maintains resident registrations. Only `/checkouts` and attachment entrances are
//! indexable; descendants are merely addressable. Deeper observation does not List content, and
//! empty children mean "no indexable children", not "empty directory". List/Glob/Grep discover
//! content; Inspect checks selected coordinates.
//!
//! Object validators bind the projection incarnation, attachment generation, and provider state
//! so alias reuse after restore or detach cannot transfer old observations to a new connection.
//! Publication also checks the generation recorded at acquisition. Possessing an Interface grants
//! no authority: Feature configuration and current provider capability/scope are
//! rechecked, as are the existing Write/Edit prior-Read and content-hash preconditions.
//!
//! Search-result entry coordinates come from typed provider paths without reobserving every result,
//! so later disappearance does not undo successful discovery. Losing the connection after a
//! successful Write/Edit/Create, or exceeding a mutation deadline, can leave the outcome unknown.
//! Interrupting a future does not roll back side effects.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use agen::tool::ToolError;
use async_trait::async_trait;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use wip_protocol::{
    Documentation, INTERFACE_FORMAT_V1, InterfaceDescriptor, Object, OperationDeclaration,
    ParameterDeclaration, ProtocolError, ProtocolErrorCode, ReturnDeclaration, TypeExpr, Value,
};
use workdir::{
    CheckoutObservation, EntryKind, WorkdirPath, WorkdirSessionCapability as Cap,
    WorkdirSessionRouter,
};

use crate::feature::builtin::manage_workdir::wip::{decode_identity, encode_identity};
use crate::wip::{
    WipCallContext, WipMountError, WipMountRegistry, WipOperationError, WipOperationHandler,
    WipOperationOutput, WipProjection, WipProjectionKind, WipPublication, WipSubtreeMount,
    WipSubtreeProvider, json_to_wip, wip_to_json,
};

const ROOT: &str = "/checkouts";
const MAX_NODES: usize = 1024;
const DEADLINE: Duration = Duration::from_secs(30);
const VALIDATOR_FORMAT: &[u8] = b"checkout:v1:";
const DIGEST_LEN: usize = 32;

/// Return a stable, injective attachment-local entrance, never a host path.
pub fn checkout_root(alias: &str) -> String {
    format!("{ROOT}/{}", encode_identity(alias))
}

/// Register the native content namespace independently of inventory/lifecycle
/// Features. Provider capabilities remain an independent ceiling on Feature configuration.
pub fn mount_checkouts(
    registry: &mut WipMountRegistry,
    router: Arc<WorkdirSessionRouter>,
    tracker: tools::Tracker,
    enabled: bool,
    read_only: bool,
) -> Result<(), WipMountError> {
    if !enabled {
        return Ok(());
    }
    registry.allocate_namespace("checkout", "checkouts")?;
    let provider = Arc::new(Provider {
        router,
        tracker,
        enabled,
        read_only,
        incarnation: uuid::Uuid::now_v7().to_string(),
        permits: Arc::new(tokio::sync::Semaphore::new(16)),
        deadline: DEADLINE,
    });
    registry.mount(provider.collection())?;
    registry.replace_compatibility_tools(ROOT, ["Read", "Edit", "Write", "Glob", "Grep"])?;
    registry.mount_subtree(WipSubtreeMount {
        root: ROOT.into(),
        provider: Arc::new(provider),
    })
}

struct Provider {
    router: Arc<WorkdirSessionRouter>,
    tracker: tools::Tracker,
    enabled: bool,
    read_only: bool,
    incarnation: String,
    permits: Arc<tokio::sync::Semaphore>,
    deadline: Duration,
}

impl Provider {
    fn parse(&self, path: &str) -> Option<(String, WorkdirPath)> {
        wip_protocol::validate_path(path).ok()?;
        let rest = path.strip_prefix("/checkouts/")?;
        let (slug, tail) = rest.split_once('/').unwrap_or((rest, ""));
        if tail.contains('\0') {
            return None;
        }
        Some((decode_identity(slug)?, WorkdirPath::new(tail).ok()?))
    }
    fn lifetime_stamp(
        &self,
        alias: &str,
        generation: u64,
        workdir: &str,
        target: &WorkdirPath,
    ) -> [u8; DIGEST_LEN] {
        let mut hash = Sha256::new();
        for value in [
            self.incarnation.as_bytes(),
            alias.as_bytes(),
            &generation.to_be_bytes(),
            workdir.as_bytes(),
            target.as_str().as_bytes(),
        ] {
            hash.update(value.len().to_be_bytes());
            hash.update(value);
        }
        hash.finalize().into()
    }
    // Reject-only identity: neither decoding nor matching this envelope grants
    // observation authority. Full provider-state comparison still follows live auth.
    fn admits_lifetime(validator: Option<&[u8]>, stamp: &[u8; DIGEST_LEN]) -> bool {
        validator.is_some_and(|bytes| {
            bytes.len() == VALIDATOR_FORMAT.len() + 2 * DIGEST_LEN
                && bytes.starts_with(VALIDATOR_FORMAT)
                && &bytes[VALIDATOR_FORMAT.len()..VALIDATOR_FORMAT.len() + DIGEST_LEN] == stamp
        })
    }
    fn wrap_validator(
        &self,
        alias: &str,
        generation: u64,
        workdir: &str,
        target: &WorkdirPath,
        capabilities: workdir::WorkdirSessionCapabilities,
        raw: &[u8],
    ) -> Vec<u8> {
        let mut hash = Sha256::new();
        for value in [
            self.incarnation.as_bytes(),
            alias.as_bytes(),
            &generation.to_be_bytes(),
            workdir.as_bytes(),
            target.as_str().as_bytes(),
            format!("{capabilities:?}").as_bytes(),
            raw,
        ] {
            hash.update(value.len().to_be_bytes());
            hash.update(value);
        }
        let mut validator = Vec::with_capacity(VALIDATOR_FORMAT.len() + 2 * DIGEST_LEN);
        validator.extend_from_slice(VALIDATOR_FORMAT);
        validator.extend_from_slice(&self.lifetime_stamp(alias, generation, workdir, target));
        validator.extend_from_slice(&hash.finalize());
        validator
    }
    fn collection(self: &Arc<Self>) -> WipProjection {
        let mut state = Sha256::new();
        state.update(&self.incarnation);
        for alias in self.router.aliases() {
            if let Ok(s) = self.router.resolve(Some(alias.as_str())) {
                state.update(alias.as_str());
                state.update(s.generation.to_be_bytes());
                state.update(s.session.workdir().id().as_str());
                state.update(format!("{:?}", s.session.capabilities()));
            }
        }
        self.project(
            ROOT,
            descriptor(vec![{
                let mut op = operation(
                    "list",
                    "List accessible checkout entrances (not filesystem contents)",
                    vec![],
                );
                op.returns.r#type = TypeExpr::Json;
                op
            }]),
            state.finalize().to_vec(),
            "collection",
            Arc::new(Collection {
                provider: self.clone(),
            }),
        )
    }
    fn project(
        &self,
        path: &str,
        descriptor: InterfaceDescriptor,
        validator: Vec<u8>,
        kind: &str,
        handler: Arc<dyn WipOperationHandler>,
    ) -> WipProjection {
        let interface = crate::wip::contextual_reference(
            &format!("yoi.checkout/{}/{kind}/v1", self.incarnation),
            path,
        );
        let interface_validator = Sha256::digest(format!("{descriptor:?}")).to_vec();
        WipProjection {
            route: path.into(),
            capability: format!("checkout:{kind}"),
            kind: WipProjectionKind::Native,
            object: Object {
                name: path.rsplit('/').next().unwrap_or_default().into(),
                documentation: wip_protocol::Documentation {
                    summary: format!("Attached Workdir {kind}"),
                    details: String::new(),
                },
                interfaces: vec![interface.clone()],
                r#ref: None,
                validator: Some(validator),
            },
            interface,
            descriptor,
            interface_validator: Some(interface_validator),
            handler,
        }
    }
    async fn node(self: &Arc<Self>, path: &str) -> Result<Option<WipProjection>, ProtocolError> {
        Ok(self
            .publication_inner(path, None)
            .await?
            .map(|p| p.projection))
    }
    async fn publication_inner(
        self: &Arc<Self>,
        path: &str,
        expected: Option<&wip_protocol::Target>,
    ) -> Result<Option<WipPublication>, ProtocolError> {
        if !self.enabled {
            return Ok(None);
        }
        if path == ROOT {
            return WipPublication::self_scoped(self.collection()).map(Some);
        }
        let Some((alias, target)) = self.parse(path) else {
            return Ok(None);
        };
        let Ok(selected) = self.router.resolve(Some(&alias)) else {
            return Ok(None);
        };
        let workdir = selected.session.workdir().id().as_str().to_owned();
        if let Some(expected) = expected
            && !Self::admits_lifetime(
                expected.validator.as_deref(),
                &self.lifetime_stamp(&alias, selected.generation, &workdir, &target),
            )
        {
            return Err(error(
                ProtocolErrorCode::ValidatorMismatch,
                "checkout lifetime is stale or unavailable; inspect the target again",
            ));
        }
        // Keep this routed handle across authorization/observation. Resolving the
        // alias again for observation could transfer admission to its replacement.
        let observation = match selected.session.checkout_observe(target.clone()).await {
            Ok(o) => o,
            Err(failure) => {
                // Internal diagnostic enrichment is transparent to WIP's existing
                // unavailable/refusal classification, including remote providers.
                if matches!(
                    failure.classification_source(),
                    workdir::WorkdirError::Denied(_)
                        | workdir::WorkdirError::OutOfScope(_)
                        | workdir::WorkdirError::NotFound(_)
                        | workdir::WorkdirError::SessionClosed
                        | workdir::WorkdirError::UnsupportedOperation(_)
                        | workdir::WorkdirError::Unsupported(_)
                ) {
                    return Ok(None);
                }
                return Err(error(
                    ProtocolErrorCode::Internal,
                    "checkout observation unavailable",
                ));
            }
        };
        if !matches!(observation.kind, EntryKind::File | EntryKind::Directory) {
            return Ok(None);
        }
        if !self.router.resolve(Some(&alias)).is_ok_and(|current| {
            current.generation == selected.generation
                && current.session.workdir().id().as_str() == workdir
        }) {
            return Err(error(
                ProtocolErrorCode::ValidatorMismatch,
                "attachment changed during checkout observation",
            ));
        }
        let projection = self.entry_projection(
            path,
            &alias,
            selected.generation,
            &workdir,
            target,
            observation,
        );
        Ok(projection.map(|projection| WipPublication {
            projection,
            scope: None,
        }))
    }
    fn entry_projection(
        self: &Arc<Self>,
        path: &str,
        alias: &str,
        generation: u64,
        workdir: &str,
        target: WorkdirPath,
        observation: CheckoutObservation,
    ) -> Option<WipProjection> {
        use crate::file_operation::Contract as C;
        let has = |cap| {
            self.enabled
                && observation.capabilities.supports(cap)
                && (!self.read_only || !matches!(cap, Cap::Write | Cap::Edit))
        };
        let mut contracts = Vec::new();
        let kind = if observation.kind == EntryKind::File {
            if has(Cap::Read) {
                contracts.extend([C::ReadLines, C::SearchText, C::ReadBytes]);
            }
            if has(Cap::Edit) {
                contracts.push(C::Edit);
            }
            if has(Cap::Write) {
                contracts.push(C::Write);
            }
            "file"
        } else {
            if has(Cap::Read) {
                contracts.push(C::List);
            }
            if has(Cap::Glob) {
                contracts.push(C::Glob);
            }
            if has(Cap::Grep) {
                contracts.push(C::Grep);
            }
            if has(Cap::Write) {
                contracts.push(C::CreateFile);
            }
            "directory"
        };
        let primary = *contracts.first()?;
        let validator = self.wrap_validator(
            alias,
            generation,
            workdir,
            &target,
            observation.capabilities,
            &observation.validator,
        );
        let handler = Arc::new(FileHandler {
            provider: self.clone(),
            alias: alias.into(),
            generation,
            workdir: workdir.into(),
            target,
            observation,
        });
        let mut projection = self.project(path, primary.descriptor(), validator, kind, handler);
        projection.interface = primary.reference();
        projection.interface_validator = Some(primary.validator());
        projection.object.interfaces = Vec::new();
        crate::file_operation::expose(&mut projection, contracts);
        Some(projection)
    }
}

impl Provider {
    async fn bounded_publication(
        self: &Arc<Self>,
        path: &str,
        expected: Option<&wip_protocol::Target>,
    ) -> Result<Option<WipPublication>, ProtocolError> {
        let _permit = tokio::time::timeout(self.deadline, self.permits.acquire())
            .await
            .map_err(|_| {
                error(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "checkout concurrency deadline",
                )
            })?
            .map_err(|_| error(ProtocolErrorCode::Internal, "checkout unavailable"))?;
        tokio::time::timeout(self.deadline, self.publication_inner(path, expected))
            .await
            .map_err(|_| {
                error(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "checkout observation deadline",
                )
            })?
    }
}

#[async_trait]
impl WipSubtreeProvider for Arc<Provider> {
    async fn publication(&self, path: &str) -> Result<Option<WipPublication>, ProtocolError> {
        self.bounded_publication(path, None).await
    }
    async fn publication_for_call(
        &self,
        target: &wip_protocol::Target,
    ) -> Result<Option<WipPublication>, ProtocolError> {
        self.bounded_publication(&target.path, Some(target)).await
    }
    async fn children(&self, path: &str) -> Result<Vec<String>, ProtocolError> {
        let _permit = tokio::time::timeout(self.deadline, self.permits.acquire())
            .await
            .map_err(|_| {
                error(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "checkout capacity deadline",
                )
            })?
            .map_err(|_| error(ProtocolErrorCode::Internal, "checkout unavailable"))?;
        tokio::time::timeout(self.deadline, self.children_inner(path))
            .await
            .map_err(|_| {
                error(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "checkout enumeration deadline",
                )
            })?
    }
}

impl Provider {
    async fn children_inner(self: &Arc<Self>, path: &str) -> Result<Vec<String>, ProtocolError> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        if path == ROOT {
            let before = self.collection().object.validator.unwrap();
            if self.router.aliases().len() > MAX_NODES {
                return Err(error(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "too many checkouts",
                ));
            }
            let mut paths = Vec::new();
            for alias in self.router.aliases() {
                let p = checkout_root(alias.as_str());
                if self.node(&p).await?.is_some() {
                    paths.push(p);
                }
            }
            if before != self.collection().object.validator.unwrap() {
                return Err(error(
                    ProtocolErrorCode::ValidatorMismatch,
                    "attachment collection changed",
                ));
            }
            return Ok(paths);
        }
        // Contents are addressable, but never indexable. Host observe already
        // resolves the requested Object; no provider content List is needed.
        Ok(Vec::new())
    }
}

struct Collection {
    provider: Arc<Provider>,
}
#[async_trait]
impl WipOperationHandler for Collection {
    fn is_visible(&self) -> bool {
        self.provider.enabled
    }
    fn operation_available(&self, operation: &str) -> bool {
        self.provider.enabled && operation == "list"
    }
    async fn call(
        &self,
        operation: &str,
        arguments: &BTreeMap<String, Value>,
        _context: WipCallContext,
    ) -> Result<WipOperationOutput, WipOperationError> {
        if !self.provider.enabled {
            return Err(protocol(
                ProtocolErrorCode::PermissionDenied,
                "filesystem Feature is disabled",
            ));
        }
        if operation != "list" || !arguments.is_empty() {
            return Err(protocol(
                ProtocolErrorCode::InvalidArguments,
                "list accepts no arguments",
            ));
        }
        let before = self.provider.collection().object.validator.unwrap();
        let paths = Arc::new(self.provider.clone())
            .children(ROOT)
            .await
            .map_err(WipOperationError::Protocol)?;
        let mut items = Vec::new();
        for path in paths {
            let (alias, _) = self.provider.parse(&path).expect("generated checkout path");
            let s = self.provider.router.resolve(Some(&alias)).map_err(|_| {
                protocol(ProtocolErrorCode::ValidatorMismatch, "attachment changed")
            })?;
            items.push(json!({"path":path,"slug":encode_identity(&alias),"alias":alias,
                "working_directory_id":s.session.workdir().id().as_str(),"generation":s.generation}));
        }
        let value = json_to_wip(&json!({"items":items}))
            .map_err(|_| protocol(ProtocolErrorCode::Internal, "invalid checkout result"))?;
        let after = self.provider.collection().object.validator.unwrap();
        if before != after {
            return Err(protocol(
                ProtocolErrorCode::ValidatorMismatch,
                "attachment collection changed",
            ));
        }
        Ok(WipOperationOutput::native_with_validator(value, after))
    }
}

struct FileHandler {
    provider: Arc<Provider>,
    alias: String,
    generation: u64,
    workdir: String,
    target: WorkdirPath,
    observation: CheckoutObservation,
}
impl FileHandler {
    fn check_connection(&self) -> Result<(), WipOperationError> {
        if self
            .provider
            .router
            .resolve(Some(&self.alias))
            .is_ok_and(|s| {
                s.generation == self.generation && s.session.workdir().id().as_str() == self.workdir
            })
        {
            Ok(())
        } else {
            Err(protocol(
                ProtocolErrorCode::ValidatorMismatch,
                "attachment changed while publishing result",
            ))
        }
    }
    /// Classify post-success publication failures separately from pre-effect
    /// provider errors; result coordinates remain lazy for all operations.
    fn publish_result(
        &self,
        tool: &str,
        result: tools::CheckoutToolOutput,
    ) -> Result<WipOperationOutput, WipOperationError> {
        // Coordinates are not observations. Never prefetch unselected results;
        // a vanished entry cannot fail a successful discovery Operation.
        self.check_connection().map_err(|error| {
            if matches!(tool, "Write" | "Edit" | "Create") {
                // The provider has already succeeded: connection loss while
                // publishing cannot prove that a committed effect was rejected.
                WipOperationError::OutcomeUnknown(
                    "completed file operation lost its attachment before result publication".into(),
                )
            } else {
                error
            }
        })?;
        let mut fields = BTreeMap::from([("summary".into(), Value::String(result.output.summary))]);
        if let Some(content) = result.output.content {
            fields.insert("content".into(), Value::String(content));
        }
        let items = if let Some(listing) = result.listing {
            fields.insert("truncated".into(), Value::Boolean(listing.truncated));
            if let Some(after) = listing.next_after {
                fields.insert("after".into(), cursor_value(&self.alias, &after));
            }
            listing
                .entries
                .into_iter()
                .map(|item| {
                    Value::Record(BTreeMap::from([
                        (
                            "entry".into(),
                            Value::String(object_path(&self.alias, &item.path)),
                        ),
                        ("kind".into(), Value::String(kind_name(item.kind).into())),
                        (
                            "size".into(),
                            Value::Integer(i64::try_from(item.size).unwrap_or(i64::MAX)),
                        ),
                    ]))
                })
                .collect()
        } else {
            result
                .paths
                .iter()
                .map(|path| {
                    Value::Record(BTreeMap::from([(
                        "entry".into(),
                        Value::String(object_path(&self.alias, path)),
                    )]))
                })
                .collect()
        };
        fields.insert("items".into(), Value::List(items));
        let value = Value::Record(fields);
        if let Some(raw) = result.validator {
            Ok(WipOperationOutput::native_with_validator(
                value,
                self.provider.wrap_validator(
                    &self.alias,
                    self.generation,
                    &self.workdir,
                    &self.target,
                    self.observation.capabilities,
                    &raw,
                ),
            ))
        } else {
            Ok(WipOperationOutput::native(value))
        }
    }
}
#[async_trait]
impl WipOperationHandler for FileHandler {
    async fn call(
        &self,
        operation: &str,
        arguments: &BTreeMap<String, Value>,
        context: WipCallContext,
    ) -> Result<WipOperationOutput, WipOperationError> {
        if !self.provider.enabled
            || (self.provider.read_only && matches!(operation, "edit" | "write" | "create_file"))
        {
            return Err(protocol(
                ProtocolErrorCode::PermissionDenied,
                "filesystem Feature does not provide this operation",
            ));
        }
        if operation == "read_bytes" {
            let (offset, limit) = crate::file_operation::byte_range(arguments)?;
            let _permit =
                tokio::time::timeout(self.provider.deadline, self.provider.permits.acquire())
                    .await
                    .map_err(|_| {
                        protocol(
                            ProtocolErrorCode::ResourceLimitExceeded,
                            "byte read capacity deadline",
                        )
                    })?
                    .map_err(|_| protocol(ProtocolErrorCode::Internal, "byte read unavailable"))?;
            let (read, raw) = tokio::time::timeout(
                self.provider.deadline,
                tools::checkout::read_checkout_bytes(
                    self.provider.router.clone(),
                    &self.alias,
                    self.generation,
                    self.target.clone(),
                    self.observation.validator.clone(),
                    offset,
                    limit,
                ),
            )
            .await
            .map_err(|_| {
                protocol(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "byte read deadline",
                )
            })?
            .map_err(map_workdir_tool_error)?;
            self.check_connection()?;
            let value = crate::file_operation::bytes_result(arguments, &read.bytes, read.eof)?;
            return Ok(WipOperationOutput::native_with_validator(
                value,
                self.provider.wrap_validator(
                    &self.alias,
                    self.generation,
                    &self.workdir,
                    &self.target,
                    self.observation.capabilities,
                    &raw,
                ),
            ));
        }
        if matches!(operation, "read_lines" | "search_text") {
            let (offset, limit) =
                crate::file_operation::window(arguments, operation == "search_text")?;
            let _permit =
                tokio::time::timeout(self.provider.deadline, self.provider.permits.acquire())
                    .await
                    .map_err(|_| {
                        protocol(
                            ProtocolErrorCode::ResourceLimitExceeded,
                            "text read capacity deadline",
                        )
                    })?
                    .map_err(|_| protocol(ProtocolErrorCode::Internal, "text read unavailable"))?;
            let result = tokio::time::timeout(
                self.provider.deadline,
                tools::checkout::read_checkout_text(
                    self.provider.router.clone(),
                    self.provider.tracker.clone(),
                    &self.alias,
                    self.generation,
                    self.target.clone(),
                    self.observation.validator.clone(),
                    offset,
                    limit,
                    crate::file_operation::MAX_BYTES,
                ),
            )
            .await
            .map_err(|_| {
                protocol(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "text read deadline",
                )
            })?
            .map_err(map_workdir_tool_error)?;
            let (read, validator, record_read) = result;
            self.check_connection()?;
            if read.byte_truncated {
                return Err(protocol(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "text line window exceeds the provider byte budget; use byte ranges",
                ));
            }
            let text = String::from_utf8_lossy(&read.bytes);
            let value = crate::file_operation::page_result(
                operation,
                arguments,
                &text,
                offset,
                read.truncated,
            )?;
            // Only a successfully rendered Read can establish mutation authority.
            // Search and failed result budgets must leave prior-Read history unchanged.
            if operation == "read_lines" {
                record_read();
            }
            return Ok(match validator {
                Some(raw) => WipOperationOutput::native_with_validator(
                    value,
                    self.provider.wrap_validator(
                        &self.alias,
                        self.generation,
                        &self.workdir,
                        &self.target,
                        self.observation.capabilities,
                        &raw,
                    ),
                ),
                None => WipOperationOutput::native(value),
            });
        }
        let tool = match operation {
            "list" => "List",
            "read" => "Read",
            "edit" => "Edit",
            "write" => "Write",
            "create_file" => "Create",
            "glob" => "Glob",
            "grep" => "Grep",
            _ => {
                return Err(protocol(
                    ProtocolErrorCode::OperationNotFound,
                    "unknown checkout operation",
                ));
            }
        };
        let mut args = serde_json::Map::new();
        for (k, v) in arguments {
            args.insert(
                k.clone(),
                wip_to_json(v).map_err(|_| {
                    protocol(
                        ProtocolErrorCode::InvalidArguments,
                        "invalid checkout argument",
                    )
                })?,
            );
        }
        if tool == "List" {
            if let Some(after) = args.get_mut("after") {
                let entry = after.get("entry").and_then(Json::as_str).ok_or_else(|| {
                    protocol(
                        ProtocolErrorCode::InvalidArguments,
                        "after requires an entry",
                    )
                })?;
                let Some((alias, path)) = self.provider.parse(entry) else {
                    return Err(protocol(
                        ProtocolErrorCode::InvalidArguments,
                        "invalid continuation entry",
                    ));
                };
                if alias != self.alias || object_path(&alias, &path) != entry {
                    return Err(protocol(
                        ProtocolErrorCode::InvalidArguments,
                        "continuation must belong to this checkout",
                    ));
                }
                let fields = after.as_object_mut().ok_or_else(|| {
                    protocol(ProtocolErrorCode::InvalidArguments, "invalid continuation")
                })?;
                fields.remove("entry");
                fields.insert("path".into(), json!(path.as_str()));
            }
        }
        let _permit = tokio::time::timeout(self.provider.deadline, self.provider.permits.acquire())
            .await
            .map_err(|_| {
                protocol(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "checkout operation capacity deadline",
                )
            })?
            .map_err(|_| protocol(ProtocolErrorCode::Internal, "checkout unavailable"))?;
        let deadline = tokio::time::Instant::now() + self.provider.deadline;
        let result = tokio::time::timeout_at(
            deadline,
            tools::execute_checkout_tool(
                self.provider.router.clone(),
                self.provider.tracker.clone(),
                &self.alias,
                self.generation,
                self.target.clone(),
                self.observation.validator.clone(),
                tool,
                Json::Object(args),
                context.execution,
            ),
        )
        .await
        .map_err(|_| {
            if matches!(tool, "Write" | "Edit" | "Create") {
                WipOperationError::OutcomeUnknown("file operation deadline after dispatch".into())
            } else {
                protocol(
                    ProtocolErrorCode::ResourceLimitExceeded,
                    "file operation deadline",
                )
            }
        })?
        .map_err(map_workdir_tool_error)?;
        self.publish_result(tool, result)
    }
}

fn object_path(alias: &str, path: &WorkdirPath) -> String {
    if path.is_root() {
        checkout_root(alias)
    } else {
        format!("{}/{}", checkout_root(alias), path.as_str())
    }
}
fn operation(
    name: &str,
    summary: &str,
    parameters: Vec<ParameterDeclaration>,
) -> OperationDeclaration {
    OperationDeclaration {
        name: name.into(),
        documentation: Documentation {
            summary: summary.into(),
            details: String::new(),
        },
        parameters,
        returns: ReturnDeclaration {
            documentation: Default::default(),
            r#type: TypeExpr::Json,
        },
    }
}
fn kind_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Directory => "directory",
        EntryKind::File => "file",
        EntryKind::Symlink => "symlink",
        EntryKind::Other => "other",
    }
}
fn cursor_value(alias: &str, cursor: &workdir::ListCursor) -> Value {
    Value::Record(BTreeMap::from([
        ("kind".into(), Value::String(kind_name(cursor.kind).into())),
        (
            "entry".into(),
            Value::String(object_path(alias, &cursor.path)),
        ),
    ]))
}
fn descriptor(operations: Vec<OperationDeclaration>) -> InterfaceDescriptor {
    InterfaceDescriptor{format:INTERFACE_FORMAT_V1.into(),documentation:Documentation{summary:"AI-oriented attached Workdir operations".into(),details: "The route binds attachment and target. Line offsets are zero-based; text output numbers lines from one. Read-before-write and provider validators are both required. Paths are Worldspace references, never host paths.".into()},types:Vec::new(),operations}
}
fn error(code: ProtocolErrorCode, message: &str) -> ProtocolError {
    ProtocolError {
        code,
        message: message.into(),
    }
}
fn protocol(code: ProtocolErrorCode, message: &str) -> WipOperationError {
    WipOperationError::Protocol(error(code, message))
}
fn map_workdir_tool_error(error: tools::WorkdirToolError) -> WipOperationError {
    let (source, failure) = error.into_parts();
    let source = map_tool_error(source);
    let Some(mut failure) = failure else {
        return source;
    };
    match source {
        WipOperationError::Protocol(error) => {
            WipOperationError::protocol_with_failure(error, failure)
        }
        WipOperationError::ProviderNotDispatched(_) => {
            WipOperationError::ProviderNotDispatched(Some(failure))
        }
        WipOperationError::OutcomeUnknown(message) => {
            // Native settlement stays unknown even for non-explicit transport/IO
            // failures. Content pruning must not remove the non-resend guidance.
            failure.summary.push_str(" Checkout result unknown; do not automatically resend; inspect current state before deciding recovery.");
            WipOperationError::outcome_unknown_with_failure(message, failure)
        }
        source => source,
    }
}

fn map_tool_error(e: ToolError) -> WipOperationError {
    match e {
        ToolError::InvalidArgument(_) => protocol(
            ProtocolErrorCode::InvalidArguments,
            "invalid file arguments or read-before-write requirement",
        ),
        ToolError::StructuredConflict { code, .. } => match code.as_str() {
            "checkout_denied" => protocol(
                ProtocolErrorCode::PermissionDenied,
                "file operation refused before effects",
            ),
            "checkout_invalid" => protocol(
                ProtocolErrorCode::InvalidArguments,
                "invalid checkout operation or target",
            ),
            "checkout_not_dispatched" => WipOperationError::ProviderNotDispatched(None),
            "checkout_unavailable" => protocol(
                ProtocolErrorCode::ResourceLimitExceeded,
                "checkout provider declined before effects",
            ),
            "checkout_stale" => protocol(
                ProtocolErrorCode::ValidatorMismatch,
                "file or attachment observation is stale; rediscover and reread",
            ),
            _ => WipOperationError::OutcomeUnknown("unclassified file operation failure".into()),
        },
        ToolError::ExecutionFailure(output) => WipOperationError::ExecutionFailure(output),
        ToolError::Cancelled(o) => WipOperationError::Cancelled(o),
        ToolError::Interrupted(o) => WipOperationError::Interrupted(o),
        _ => WipOperationError::OutcomeUnknown(
            "file operation failed; inspect current state before retry".into(),
        ),
    }
}

#[cfg(test)]
#[path = "checkout_race_tests.rs"]
pub(crate) mod race_tests;
