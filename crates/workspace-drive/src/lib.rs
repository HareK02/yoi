#![doc = include_str!("../README.md")]

mod blob;
pub mod failure;
mod migrations;
use migrations::MIGRATIONS;

use feature_storage::{
    FeatureDatabase, FeatureRegistration, FeatureStorageError, RegisteredFeature,
    ScopedFeatureStorage,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Arc};
use uuid::Uuid;

pub type Result<T> = std::result::Result<T, Error>;
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_READ_BYTES: usize = 1024 * 1024;
pub const MAX_PAGE: usize = 200;
pub const MAX_SEARCH_NODES: usize = 128;
pub const MAX_SEARCH_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_NAME_BYTES: usize = 255;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid Drive request: {0}")]
    Invalid(String),
    #[error("Drive node no longer exists")]
    NotFound,
    #[error("Drive node changed, name is taken, or request identity conflicts")]
    Conflict,
    #[error("Drive access denied")]
    Denied,
    #[error("Workspace Drive is fenced for deletion")]
    Fenced,
    #[error("Drive storage failure: {0}")]
    Storage(#[from] FeatureStorageError),
    #[error("Drive metadata failure: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("stored Drive content length disagrees with the selected file")]
    BlobLengthMismatch,
    #[error("Drive blob failure: {0}")]
    Blob(#[from] blob::BlobError),
    #[error("Drive result encoding failure: {0}")]
    Encoding(#[from] serde_json::Error),
}

// Decimal strings at the external boundary avoid JavaScript's 53-bit limit.
macro_rules! decimal_id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(i64);
        impl $name {
            pub fn get(self) -> i64 {
                self.0
            }
        }
        impl TryFrom<String> for $name {
            type Error = String;
            fn try_from(value: String) -> std::result::Result<Self, String> {
                let n: i64 = value.parse().map_err(|_| "invalid decimal identifier")?;
                if n <= 0 || n.to_string() != value {
                    return Err("invalid decimal identifier".into());
                }
                Ok(Self(n))
            }
        }
        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0.to_string()
            }
        }
    };
}
decimal_id!(NodeId);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    File,
    Directory,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
/// Public projection of a node with a stable Workspace-local ID.
/// IDs are never reused after deletion and use decimal strings in JSON to preserve JavaScript precision.
/// Blob keys and physical paths are excluded from the public projection.
pub struct Node {
    pub id: NodeId,
    pub workspace_id: String,
    pub parent_id: Option<NodeId>,
    pub name: String,
    pub kind: Kind,
    /// Request ID of the last committed mutation. Only the immutable root has an empty value.
    pub last_mutation_id: String,
    pub size: u64,
    pub content_type: Option<String>,
    pub updated_by: String,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
/// Document mutations based on an observed commit request ID.
/// Update/Relocate/Delete compare the expected mutation ID with the current value in the same transaction.
/// Conflicts use neither counters nor timestamps; only one concurrent mutation based on the same observation commits.
pub enum Mutation {
    CreateFolder {
        parent: NodeId,
        name: String,
    },
    CreateFile {
        parent: NodeId,
        name: String,
        content_type: String,
        bytes: Vec<u8>,
    },
    Update {
        id: NodeId,
        expected_mutation_id: String,
        content_type: String,
        bytes: Vec<u8>,
    },
    Relocate {
        id: NodeId,
        expected_mutation_id: String,
        parent: NodeId,
        name: String,
    },
    Delete {
        id: NodeId,
        expected_mutation_id: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MutationResult {
    pub node: Node,
    pub deleted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RequestStatus {
    /// No committed receipt exists at this observation point.
    /// Does not prove an in-flight concurrent request will not commit; retry with the same identity and payload.
    Uncommitted,
    Committed {
        result: MutationResult,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Page {
    pub nodes: Vec<Node>,
    pub next_after: Option<NodeId>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct ReadChunk {
    pub id: NodeId,
    pub last_mutation_id: String,
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub eof: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct TextChunk {
    pub id: NodeId,
    pub last_mutation_id: String,
    pub offset: u64,
    pub text: String,
    pub eof: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct SearchPage {
    pub nodes: Vec<Node>,
    pub next_after: Option<NodeId>,
    pub examined: usize,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct CollectionPage {
    pub removed: usize,
    pub next_after: Option<String>,
}

type Authorizer = dyn Fn(&Connection, bool) -> Result<()> + Send + Sync;
type AuthorityFence = dyn Fn() -> Result<Box<dyn std::any::Any>> + Send + Sync;

/// Workspace-scoped storage of the latest document tree.
/// SQLite is authoritative for the tree and latest blob references; names/parents never determine blob paths.
/// The root is immutable, names undergo no normalization or case folding, and ordinary folder deletion requires an empty folder.
///
/// Uploads, tree mutations, reads, and GC serialize through the same IMMEDIATE transaction.
/// Processes must share the same metadata DB and blob root; distributed writes through independent DBs are unsupported.
/// Operations are synchronous, so async Hosts use blocking threads.
/// No mechanism snapshots DB and blobs together; metadata backup alone cannot restore content.
#[derive(Clone)]
pub struct Drive {
    authorizer: Option<Arc<Authorizer>>,
    authority_fence: Option<Arc<AuthorityFence>>,
    before_publication: Option<Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    database: FeatureDatabase,
    authority_database: Option<FeatureDatabase>,
    blobs: Arc<blob::BlobStore>,
    workspace_id: String,
    _storage: ScopedFeatureStorage,
}

impl Drive {
    pub fn register(storage: &ScopedFeatureStorage) -> feature_storage::Result<RegisteredFeature> {
        storage.register(
            FeatureRegistration::new("workspace-drive", MIGRATIONS).with_baseline(
                3,
                "name_legacy_replay_counter",
                migrations::create_current_schema,
            ),
        )
    }
    pub fn open(
        storage: &ScopedFeatureStorage,
        registration: &RegisteredFeature,
        root: &Path,
    ) -> Result<Self> {
        let database = storage.open(registration)?;
        let blobs = blob::BlobStore::open(root)?;
        Self::open_database(storage, database, blobs, false)
    }

    /// Continue an already-owned Drive. Missing metadata or blobs do not
    /// become a request to initialize an empty replacement.
    pub fn open_existing(
        storage: &ScopedFeatureStorage,
        registration: &RegisteredFeature,
        root: &Path,
    ) -> Result<Self> {
        let identity = storage.existing_identity(registration)?;
        let database = storage.open_existing(registration, &identity)?;
        let blobs = blob::BlobStore::open_existing(root)?;
        Self::open_database(storage, database, blobs, true)
    }

    fn open_database(
        storage: &ScopedFeatureStorage,
        database: FeatureDatabase,
        blobs: blob::BlobStore,
        existing: bool,
    ) -> Result<Self> {
        let workspace_id = storage.workspace_id().to_owned();
        let blobs = Arc::new(blobs);
        database.try_transaction::<_,Error>(|tx| {
            if !existing {
                tx.execute("INSERT OR IGNORE INTO drive_state(singleton,workspace_id) VALUES (1,?1)", [&workspace_id])?;
            }
            let stored: String = tx.query_row("SELECT workspace_id FROM drive_state WHERE singleton=1", [], |r| r.get(0))?;
            if stored != workspace_id { return Err(Error::Invalid("metadata belongs to another Workspace".into())); }
            if existing {
                tx.query_row("SELECT id FROM drive_nodes WHERE workspace_id=?1 AND parent_id IS NULL AND name='' AND kind='directory'", [&workspace_id], |row| row.get::<_, i64>(0))?;
            } else {
                tx.execute("INSERT OR IGNORE INTO drive_nodes(workspace_id,parent_id,name,kind,last_mutation_id,size,updated_by,updated_at_ms)
                    VALUES (?1,NULL,'','directory','',0,'server',?2)", params![workspace_id, now_ms()])?;
            }
            Ok(())
        })?;
        Ok(Self {
            authorizer: None,
            authority_fence: None,
            before_publication: None,
            authority_database: None,
            database,
            blobs,
            workspace_id,
            _storage: storage.clone(),
        })
    }
    /// Attaches a managed Host catalog using its existing physical identity owner.
    /// Each operation reacquires its lease, including operations on cached clones.
    /// Lock order is catalog lifecycle, Drive lifecycle/connection, then SQLite
    /// IMMEDIATE locks (including the attached catalog). The catalog connection
    /// mutex is released before acquiring Drive locks; only its lease spans the
    /// operation, blob I/O, and commit/rollback. Domain authorization is unchanged.
    pub fn open_with_managed_workspace_authority(
        storage: &ScopedFeatureStorage,
        registration: &RegisteredFeature,
        root: &Path,
        authority_database: &FeatureDatabase,
    ) -> Result<Self> {
        let _catalog_lease = authority_database.guard(authority_database.identity())?;
        let path: String = authority_database.try_with_connection::<_, Error>(|connection| {
            Ok(connection.query_row(
                "SELECT file FROM pragma_database_list WHERE name='main'",
                [],
                |row| row.get(0),
            )?)
        })?;
        let mut drive = Self::open(storage, registration, root)?;
        drive.attach_workspace_authority(Path::new(&path), true)?;
        drive.authority_database = Some(authority_database.clone());
        Ok(drive)
    }

    /// Attaches an unmanaged Host authority path. This does not verify or lease
    /// its physical identity; managed Hosts must use
    /// [`Self::open_with_managed_workspace_authority`] instead.
    /// IMMEDIATE transactions lock authority too, rejecting mutations through cached handles after deletion is reserved.
    /// Drive does not modify attached authority or guarantee atomic writes across DBs.
    /// Blob I/O also serializes with Host DB writes, so long operations delay other Host writes.
    /// The DB path is Host construction input, never model input.
    pub fn open_with_workspace_authority(
        storage: &ScopedFeatureStorage,
        registration: &RegisteredFeature,
        root: &Path,
        authority_database: &Path,
    ) -> Result<Self> {
        let drive = Self::open(storage, registration, root)?;
        drive.attach_workspace_authority(authority_database, false)?;
        Ok(drive)
    }

    fn attach_workspace_authority(&self, authority_database: &Path, refresh: bool) -> Result<()> {
        let path = authority_database
            .to_str()
            .ok_or_else(|| Error::Invalid("authority database path must be UTF-8".into()))?;
        if !authority_database.is_file() {
            return Err(Error::Invalid(
                "Workspace authority database is missing".into(),
            ));
        }
        self.database.try_with_connection::<_, Error>(|c| {
            let existing: Option<String> = c
                .query_row(
                    "SELECT file FROM pragma_database_list WHERE name='yoi_workspace_authority'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            match existing {
                Some(old) if Path::new(&old) != authority_database => Err(Error::Invalid(
                    "Drive already bound to a different Workspace authority".into(),
                )),
                Some(_) if !refresh => Ok(()),
                existing => {
                    // A cached primary connection may still have an attachment
                    // from an earlier catalog handle. Rebind under the new
                    // owner's lease rather than accepting path equality alone.
                    if existing.is_some() {
                        c.execute_batch("DETACH DATABASE yoi_workspace_authority")?;
                    }
                    c.execute("ATTACH DATABASE ?1 AS yoi_workspace_authority", [path])?;
                    Ok(())
                }
            }
        })
    }
    /// Binds the caller's authorization callback to the handle and its clones.
    /// Runs inside every client operation transaction, not at binding, holding the authority lock through blob I/O and publication.
    /// Rechecks receipt replay and result queries too. Host maintenance uses unbound handles.
    pub fn with_authorizer<F>(&self, authorizer: F) -> Self
    where
        F: Fn(&Connection, bool) -> Result<()> + Send + Sync + 'static,
    {
        Self {
            authorizer: Some(Arc::new(authorizer)),
            ..self.clone()
        }
    }
    /// Reserves an upstream authority before Drive/attached-catalog admission.
    /// The returned guard spans authorization, blob I/O and COMMIT/rollback. It
    /// is reacquired on every operation/replay; it is not a cached verdict.
    /// Hosts must use the same upstream-to-catalog order as authority mutations.
    pub fn with_authority_fence<F, G>(&self, fence: F) -> Self
    where
        F: Fn() -> Result<G> + Send + Sync + 'static,
        G: 'static,
    {
        Self {
            authority_fence: Some(Arc::new(move || {
                Ok(Box::new(fence()?) as Box<dyn std::any::Any>)
            })),
            ..self.clone()
        }
    }
    /// Recheck a separate authority before publishing a local mutation. The
    /// Host must also fence authority writers with this scope's lifecycle lock;
    /// a second check alone cannot serialize revocation across databases.
    pub fn with_publication_check<F>(&self, check: F) -> Self
    where
        F: Fn() -> Result<()> + Send + Sync + 'static,
    {
        Self {
            before_publication: Some(Arc::new(check)),
            ..self.clone()
        }
    }

    fn transaction<T>(&self, operation: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let _authority_fence = self
            .authority_fence
            .as_ref()
            .map(|fence| fence())
            .transpose()?;
        // This is outside FeatureDatabase::try_transaction: releasing the lease
        // inside its callback would expose the commit/rollback window.
        let _catalog_lease = self
            .authority_database
            .as_ref()
            .map(|database| database.guard(database.identity()))
            .transpose()?;
        self.database.try_transaction(operation)
    }

    fn authorize(&self, connection: &Connection, write: bool) -> Result<()> {
        match &self.authorizer {
            Some(authorizer) => authorizer(connection, write),
            None => Ok(()),
        }
    }
    /// Early admission check, not a lease. Subsequent operations recheck authorization in their own transactions.
    pub fn check_authorized(&self, write: bool) -> Result<()> {
        self.transaction(|tx| {
            self.authorize(tx, write)?;
            accepting(tx)
        })
    }
    pub fn root(&self) -> Result<Node> {
        self.transaction(|c| {
            self.authorize(c, false)?;
            let id = c.query_row(
                "SELECT id FROM drive_nodes WHERE parent_id IS NULL",
                [],
                |r| r.get(0),
            )?;
            node(c, NodeId(id))
        })
    }
    pub fn metadata(&self, id: NodeId) -> Result<Node> {
        self.transaction(|c| {
            self.authorize(c, false)?;
            node(c, id)
        })
    }

    /// Keyset page in stable ID order, not name order or a snapshot across calls.
    /// Concurrent changes between pages may add, delete, or move entries.
    pub fn list(&self, parent: NodeId, after: Option<NodeId>, limit: usize) -> Result<Page> {
        validate_limit(limit, MAX_PAGE)?;
        self.transaction(|tx| {
            self.authorize(tx, false)?;
            directory(tx, parent)?;
            let mut stmt = tx.prepare(
                "SELECT id FROM drive_nodes WHERE parent_id=?1 AND id>?2 ORDER BY id LIMIT ?3",
            )?;
            let ids = stmt
                .query_map(
                    params![parent.0, after.map_or(0, |v| v.0), limit + 1],
                    |r| r.get::<_, i64>(0),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let has_more = ids.len() > limit;
            let nodes = ids
                .into_iter()
                .take(limit)
                .map(|id| node(tx, NodeId(id)))
                .collect::<Result<Vec<_>>>()?;
            let next_after = has_more.then(|| nodes.last().unwrap().id);
            Ok(Page { nodes, next_after })
        })
    }

    /// Reads the original committed result by request identity. Receipts survive later node deletion.
    /// Results remain readable even if the legacy receipt's payload cannot be proven for replay,
    /// but their existence never authorizes an operation with a different actor/payload.
    pub fn request_status(&self, request_id: &str) -> Result<RequestStatus> {
        validate_identity(request_id, "request_id", 128)?;
        self.transaction(|c| {
            self.authorize(c, false)?;
            let result = c
                .query_row(
                    "SELECT result_json FROM drive_receipts WHERE request_id=?1",
                    [request_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            match result {
                Some(json) => Ok(RequestStatus::Committed {
                    result: serde_json::from_str(&json)?,
                }),
                None => Ok(RequestStatus::Uncommitted),
            }
        })
    }

    /// Publishes metadata updates and a receipt in one DB commit after syncing blobs.
    /// Saving a blob alone is not success. New blobs left by sync/commit failures stay unreferenced and eligible for GC.
    /// Request IDs persist for the Workspace lifetime; replay with the same actor/payload returns the original result.
    /// The actor is trusted input from the authentication adapter; reusing an ID with a different actor/payload conflicts.
    /// Legacy replay uses only the original payload digest and proven correspondence; unknown correspondence conflicts without execution.
    pub fn mutate(
        &self,
        request_id: &str,
        actor: &str,
        mutation: Mutation,
    ) -> Result<MutationResult> {
        validate_identity(request_id, "request_id", 128)?;
        validate_identity(actor, "actor", 256)?;
        validate_mutation(&mutation)?;
        let fingerprint: String = Sha256::digest(serde_json::to_vec(&(actor, &mutation))?)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        self.transaction(|tx| {
            self.authorize(tx, true)?;
            if let Some((old_fingerprint,json)) = tx.query_row("SELECT fingerprint,result_json FROM drive_receipts WHERE request_id=?1",
                [request_id], |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()? {
                if old_fingerprint != fingerprint && !migrations::matches_legacy_replay(tx, request_id, actor, &mutation, &old_fingerprint)? {
                    return Err(Error::Conflict);
                }
                return Ok(serde_json::from_str(&json)?);
            }
            accepting(tx)?;
            let at = now_ms();
            let result = match mutation {
                Mutation::CreateFolder { parent,name } => {
                    directory(tx,parent)?;
                    insert(tx,&self.workspace_id,parent,&name,Kind::Directory,None,0,None,actor,at,request_id)?
                }
                Mutation::CreateFile { parent,name,content_type,bytes } => {
                    directory(tx,parent)?;
                    let key = Uuid::now_v7().to_string();
                    self.blobs.put(&key,&bytes)?;
                    insert(tx,&self.workspace_id,parent,&name,Kind::File,Some(&key),bytes.len(),Some(&content_type),actor,at,request_id)?
                }
                Mutation::Update { id,expected_mutation_id,content_type,bytes } => {
                    let old = changeable(tx,id,&expected_mutation_id)?;
                    if old.kind != Kind::File { return Err(Error::Invalid("cannot write a directory".into())); }
                    let key = Uuid::now_v7().to_string();
                    self.blobs.put(&key,&bytes)?;
                    cas(tx.execute("UPDATE drive_nodes SET blob_key=?1,size=?2,content_type=?3,last_mutation_id=?7,updated_by=?4,updated_at_ms=?5
                        WHERE id=?6", params![key,bytes.len(),content_type,actor,at,id.0,request_id])?)?;
                    MutationResult { node: node(tx,id)?, deleted:false }
                }
                Mutation::Relocate { id,expected_mutation_id,parent,name } => {
                    changeable(tx,id,&expected_mutation_id)?;
                    directory(tx,parent)?;
                    let cyclic: bool = tx.query_row("WITH RECURSIVE ancestors(id,parent_id) AS (
                        SELECT id,parent_id FROM drive_nodes WHERE id=?1 UNION ALL
                        SELECT n.id,n.parent_id FROM drive_nodes n JOIN ancestors a ON n.id=a.parent_id)
                        SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=?2)",params![parent.0,id.0],|r|r.get(0))?;
                    if cyclic { return Err(Error::Invalid("move would create a cycle".into())); }
                    unique(tx.execute("UPDATE drive_nodes SET parent_id=?1,name=?2,last_mutation_id=?6,updated_by=?3,updated_at_ms=?4
                        WHERE id=?5",params![parent.0,name,actor,at,id.0,request_id]))?;
                    MutationResult { node:node(tx,id)?,deleted:false }
                }
                Mutation::Delete { id,expected_mutation_id } => {
                    let old = changeable(tx,id,&expected_mutation_id)?;
                    let children: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM drive_nodes WHERE parent_id=?1)",[id.0],|r|r.get(0))?;
                    if children { return Err(Error::Conflict); }
                    cas(tx.execute("DELETE FROM drive_nodes WHERE id=?1",params![id.0])?)?;
                    MutationResult { node:old,deleted:true }
                }
            };
            tx.execute("INSERT INTO drive_receipts(request_id,fingerprint,result_json,committed_at_ms) VALUES (?1,?2,?3,?4)",
                params![request_id,fingerprint,serde_json::to_string(&result)?,at])?;
            if let Some(check) = &self.before_publication {
                check()?;
            }
            Ok(result)
        })
    }

    // The range is already bounded by authorized metadata in this transaction.
    // A second size check inside BlobStore can also observe a truncated file.
    fn read_selected(
        &self,
        tx: &Transaction<'_>,
        selected: &Node,
        range: std::ops::Range<usize>,
    ) -> Result<Vec<u8>> {
        let key: String = tx.query_row(
            "SELECT blob_key FROM drive_nodes WHERE id=?1",
            [selected.id.0],
            |r| r.get(0),
        )?;
        if self.blobs.size(&key)? != selected.size {
            return Err(Error::BlobLengthMismatch);
        }
        let expected = range.len();
        match self.blobs.read(&key, range) {
            Ok(bytes) if bytes.len() == expected => Ok(bytes),
            Ok(_) | Err(blob::BlobError::InvalidRange { .. }) => Err(Error::BlobLengthMismatch),
            Err(error) => Err(error.into()),
        }
    }

    /// Pins each chunk to the observed commit request, serializing with uploads/GC via SQL locks.
    /// Old blobs are not retained as history; updates/deletions return conflict/not-found rather than switch to latest content.
    /// Checks referenced blob existence and total length even for empty files; missing blobs are not normal empty content.
    pub fn read(
        &self,
        id: NodeId,
        expected_mutation_id: &str,
        offset: u64,
        length: usize,
    ) -> Result<ReadChunk> {
        validate_limit(length, MAX_READ_BYTES)?;
        self.transaction(|tx| {
            self.authorize(tx, false)?;
            accepting(tx)?;
            let selected = node(tx, id)?;
            if selected.last_mutation_id != expected_mutation_id {
                return Err(Error::Conflict);
            }
            if selected.kind != Kind::File {
                return Err(Error::Invalid("cannot read a directory".into()));
            }
            if offset > selected.size {
                return Err(Error::Invalid("offset beyond end of file".into()));
            }
            let end = offset.saturating_add(length as u64).min(selected.size);
            let bytes = self.read_selected(tx, &selected, offset as usize..end as usize)?;
            Ok(ReadChunk {
                id,
                last_mutation_id: selected.last_mutation_id,
                offset,
                bytes,
                eof: end == selected.size,
            })
        })
    }

    /// Reads a byte-offset range as UTF-8.
    /// Ranges splitting character boundaries or invalid UTF-8 return explicit errors, never implicit correction.
    pub fn read_text(
        &self,
        id: NodeId,
        expected_mutation_id: &str,
        offset: u64,
        length: usize,
    ) -> Result<TextChunk> {
        let chunk = self.read(id, expected_mutation_id, offset, length)?;
        let text = String::from_utf8(chunk.bytes).map_err(|_| {
            Error::Invalid("range is not valid UTF-8; select character-aligned offsets".into())
        })?;
        Ok(TextChunk {
            id,
            last_mutation_id: chunk.last_mutation_id,
            offset,
            text,
            eof: chunk.eof,
        })
    }

    /// Search with a budget limiting nodes examined after the cursor.
    /// Text inspection covers only small UTF-8 text/* blobs, never unbounded reads of large blobs.
    /// The cursor is the last examined ID, so continuation may exist even with no matches.
    pub fn search(
        &self,
        query: &str,
        text: bool,
        after: Option<NodeId>,
        budget: usize,
    ) -> Result<SearchPage> {
        validate_identity(query, "query", 256)?;
        validate_limit(budget, MAX_SEARCH_NODES)?;
        self.transaction(|tx| {
            self.authorize(tx, false)?;
            accepting(tx)?;
            let mut stmt = tx.prepare("SELECT id FROM drive_nodes WHERE parent_id IS NOT NULL AND id>?1 ORDER BY id LIMIT ?2")?;
            let ids = stmt.query_map(params![after.map_or(0,|v|v.0),budget+1],|r|r.get::<_,i64>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
            let more = ids.len()>budget;
            let mut nodes = Vec::new();
            let mut last = None;
            let mut examined = 0;
            for id in ids.into_iter().take(budget) {
                let n = node(tx,NodeId(id))?;
                last = Some(n.id); examined += 1;
                let mut matched = n.name.contains(query);
                if !matched && text && n.kind==Kind::File && n.size<=MAX_SEARCH_TEXT_BYTES as u64 && n.content_type.as_deref().is_some_and(|t|t.starts_with("text/")) {
                    let bytes = self.read_selected(tx, &n, 0..n.size as usize)?;
                    matched = std::str::from_utf8(&bytes).is_ok_and(|s|s.contains(query));
                }
                if matched { nodes.push(n); }
            }
            Ok(SearchPage { nodes, next_after:if more {last} else {None}, examined })
        })
    }

    /// Holds the same IMMEDIATE lock as readers/uploads and collects only unreferenced blobs and interrupted staging files.
    /// Includes blobs left by rollback after a crash; relies on neither grace periods nor in-process mutexes alone.
    /// Local listing scans the whole directory, but responses and retained candidates are bounded.
    /// New UUIDs may sort before the cursor, so future sweeps start at the beginning.
    pub fn collect(&self, after: Option<&str>, limit: usize) -> Result<CollectionPage> {
        validate_limit(limit, MAX_PAGE)?;
        self.transaction(|tx| {
            accepting(tx)?;
            let keys = self.blobs.list(after, limit + 1)?;
            let more = keys.len() > limit;
            let mut removed = self.blobs.cleanup_staging(limit)?;
            let mut last = None;
            for key in keys.into_iter().take(limit) {
                let referenced: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM drive_nodes WHERE blob_key=?1)",
                    [&key],
                    |r| r.get(0),
                )?;
                if !referenced {
                    self.blobs.delete(&key)?;
                    removed += 1;
                }
                last = Some(key);
            }
            Ok(CollectionPage {
                removed,
                next_after: if more { last } else { None },
            })
        })
    }
    /// Commits a persistent tombstone rejecting new operations. Receipt reads/replays never authorize new mutations.
    pub fn fence(&self) -> Result<()> {
        self.transaction(|tx| {
            tx.execute("UPDATE drive_state SET deleting=1 WHERE singleton=1", [])?;
            Ok(())
        })
    }
    /// Commits the fence first, then removes this Workspace's blobs, nodes, and receipts in a retryable manner.
    /// Retains the root and tombstone until the Host deletes the FeatureStorage scope.
    /// A Host lifecycle operation distinct from ordinary folder deletion; never processes other Workspaces' storage roots.
    pub fn purge(&self) -> Result<()> {
        self.fence()?;
        self.transaction(|tx| {
            while self.blobs.cleanup_staging(MAX_PAGE)? > 0 {}
            loop {
                let keys = self.blobs.list(None, MAX_PAGE)?;
                if keys.is_empty() {
                    break;
                }
                for key in keys {
                    self.blobs.delete(&key)?;
                }
            }
            tx.execute("DELETE FROM drive_nodes WHERE parent_id IS NOT NULL", [])?;
            tx.execute("DELETE FROM drive_receipts", [])?;
            Ok(())
        })
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
fn validate_limit(n: usize, max: usize) -> Result<()> {
    if n == 0 || n > max {
        return Err(Error::Invalid(format!("limit must be 1..={max}")));
    }
    Ok(())
}
fn validate_identity(s: &str, what: &str, max: usize) -> Result<()> {
    if s.is_empty() || s.len() > max || s.chars().any(char::is_control) {
        return Err(Error::Invalid(format!("invalid {what}")));
    }
    Ok(())
}
fn validate_name(s: &str) -> Result<()> {
    validate_identity(s, "name", MAX_NAME_BYTES)?;
    if s == "." || s == ".." || s.contains(['/', '\\']) {
        return Err(Error::Invalid("name is not a path".into()));
    }
    Ok(())
}
fn validate_content(content_type: &str, bytes: &[u8]) -> Result<()> {
    validate_identity(content_type, "content_type", 128)?;
    if !content_type.is_ascii() || !content_type.contains('/') {
        return Err(Error::Invalid("invalid content_type".into()));
    }
    if bytes.len() > MAX_FILE_BYTES {
        return Err(Error::Invalid(format!(
            "file exceeds {MAX_FILE_BYTES} bytes"
        )));
    }
    Ok(())
}
fn validate_mutation(m: &Mutation) -> Result<()> {
    match m {
        Mutation::CreateFolder { name, .. } | Mutation::Relocate { name, .. } => {
            validate_name(name)
        }
        Mutation::CreateFile {
            name,
            content_type,
            bytes,
            ..
        } => {
            validate_name(name)?;
            validate_content(content_type, bytes)
        }
        Mutation::Update {
            content_type,
            bytes,
            ..
        } => validate_content(content_type, bytes),
        Mutation::Delete { .. } => Ok(()),
    }
}
fn accepting(c: &Connection) -> Result<()> {
    if c.query_row(
        "SELECT deleting FROM drive_state WHERE singleton=1",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(Error::Fenced);
    }
    let attached: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_database_list WHERE name='yoi_workspace_authority')",
        [],
        |r| r.get(0),
    )?;
    if attached {
        let state:Option<String>=c.query_row("SELECT state FROM yoi_workspace_authority.workspaces WHERE workspace_id=(SELECT workspace_id FROM drive_state WHERE singleton=1)",[],|r|r.get(0)).optional()?;
        if state.as_deref() != Some("active") {
            return Err(Error::Fenced);
        }
    }
    Ok(())
}
fn node(c: &Connection, id: NodeId) -> Result<Node> {
    c.query_row("SELECT id,workspace_id,parent_id,name,kind,last_mutation_id,size,content_type,updated_by,updated_at_ms FROM drive_nodes WHERE id=?1",[id.0],|r| {
        Ok(Node {id:NodeId(r.get(0)?),workspace_id:r.get(1)?,parent_id:r.get::<_,Option<i64>>(2)?.map(NodeId),name:r.get(3)?,
            kind:if r.get::<_,String>(4)?=="file" {Kind::File} else {Kind::Directory},last_mutation_id:r.get(5)?,
            size:r.get::<_,i64>(6)? as u64,content_type:r.get(7)?,updated_by:r.get(8)?,updated_at_ms:r.get(9)?})
    }).optional()?.ok_or(Error::NotFound)
}
fn directory(c: &Connection, id: NodeId) -> Result<()> {
    if node(c, id)?.kind != Kind::Directory {
        Err(Error::Invalid("parent must be a directory".into()))
    } else {
        Ok(())
    }
}
// Called only inside the same IMMEDIATE transaction that publishes the mutation.
// Compare the last successful request, not time: even identical bytes or a move
// away and back cannot revive an old request. Receipts prevent request ID reuse.
// A queued update/delete based on an older observation must not overwrite/delete
// a newer commit merely because it arrives last; same-ms commits also rule out
// timestamp comparison. The check precedes blob writes and node publication.
fn changeable(c: &Transaction<'_>, id: NodeId, expected_mutation_id: &str) -> Result<Node> {
    let n = node(c, id)?;
    if n.parent_id.is_none() {
        return Err(Error::Invalid("root is immutable".into()));
    }
    validate_identity(expected_mutation_id, "expected_mutation_id", 128)?;
    if n.last_mutation_id != expected_mutation_id {
        return Err(Error::Conflict);
    }
    Ok(n)
}
fn unique(result: rusqlite::Result<usize>) -> Result<usize> {
    match result {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
        {
            Err(Error::Conflict)
        }
        other => Ok(other?),
    }
}
fn cas(changed: usize) -> Result<()> {
    if changed == 1 {
        Ok(())
    } else {
        Err(Error::Conflict)
    }
}
#[allow(clippy::too_many_arguments)]
fn insert(
    tx: &Transaction<'_>,
    workspace: &str,
    parent: NodeId,
    name: &str,
    kind: Kind,
    key: Option<&str>,
    size: usize,
    content_type: Option<&str>,
    actor: &str,
    at: i64,
    request_id: &str,
) -> Result<MutationResult> {
    unique(tx.execute("INSERT INTO drive_nodes(workspace_id,parent_id,name,kind,last_mutation_id,blob_key,size,content_type,updated_by,updated_at_ms)
        VALUES (?1,?2,?3,?4,?10,?5,?6,?7,?8,?9)",params![workspace,parent.0,name,if kind==Kind::File {"file"} else {"directory"},key,size,content_type,actor,at,request_id]))?;
    Ok(MutationResult {
        node: node(tx, NodeId(tx.last_insert_rowid()))?,
        deleted: false,
    })
}

#[cfg(test)]
mod tests;
