//! Profile selection and resolution.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::builtin_profile::{
    BUILTIN_DEFAULT_PROFILE, builtin_profile_catalog_snapshot, builtin_profile_entrypoints,
    resolve_builtin_profile_artifact,
};
use crate::config::{CompactionConfigPartial, FeatureConfigPartial, SessionConfigPartial};
use crate::model::{AuthRef, ModelManifest};
use crate::{
    EngineManifestConfig, McpConfig, McpStdioCwdPolicy, Permission, ResolveError, ScopeConfig,
    ScopeRule, SkillsConfig, SymlinkPolicy, WebConfig, WorkerManifest, WorkerManifestConfig,
    WorkerMetaConfig, paths,
};

const PROFILE_FORMAT_V1: &str = "yoi.profile.v1";
const BUILTIN_MODEL_CATALOG: &str = include_str!("../../../resources/models/builtin.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileRegistrySource {
    Builtin,
    User,
    Project,
}

impl ProfileRegistrySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User => "user",
            Self::Project => "project",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "builtin" => Some(Self::Builtin),
            "user" => Some(Self::User),
            "project" => Some(Self::Project),
            _ => None,
        }
    }
}

impl std::fmt::Display for ProfileRegistrySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProfileSelector {
    Path {
        path: PathBuf,
    },
    Named {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<ProfileRegistrySource>,
        name: String,
    },
    Default,
}

impl ProfileSelector {
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self::Path { path: path.into() }
    }
    pub fn named(name: impl Into<String>) -> Self {
        Self::Named {
            source: None,
            name: name.into(),
        }
    }
    pub fn source_named(source: ProfileRegistrySource, name: impl Into<String>) -> Self {
        Self::Named {
            source: Some(source),
            name: name.into(),
        }
    }
    pub fn parse_cli(raw: &str) -> Self {
        if raw == "default" {
            return Self::Default;
        }
        if let Some(path) = raw.strip_prefix("path:") {
            return Self::path(path);
        }
        if let Some((prefix, name)) = raw.split_once(':')
            && let Some(source) = ProfileRegistrySource::parse(prefix)
        {
            return Self::source_named(source, name);
        }
        if raw.contains('/')
            || raw.starts_with('.')
            || raw.ends_with(".json")
            || raw.ends_with(".toml")
        {
            Self::path(raw)
        } else {
            Self::named(raw)
        }
    }
    pub fn display_label(&self) -> String {
        match self {
            Self::Path { path } => path.display().to_string(),
            Self::Named { source, name } => match source {
                Some(source) => format!("{source}:{name}"),
                None => name.clone(),
            },
            Self::Default => "default".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileExecutionTarget {
    Workspace,
    Standalone,
}

impl fmt::Display for ProfileExecutionTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace => formatter.write_str("workspace"),
            Self::Standalone => formatter.write_str("standalone"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WorkspaceAuthorityRequirement {
    Flow,
    ManageWorkdir,
    Subjektiv,
    MergeRequest,
    Orchestration,
    Ticket,
    Worker,
}

impl fmt::Display for WorkspaceAuthorityRequirement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flow => formatter.write_str("feature.flow"),
            Self::ManageWorkdir => formatter.write_str("feature.manage_workdir"),
            Self::Subjektiv => formatter.write_str("feature.subjektiv"),
            Self::MergeRequest => formatter.write_str("feature.merge_request"),
            Self::Orchestration => formatter.write_str("feature.orchestration"),
            Self::Ticket => formatter.write_str("feature.ticket"),
            Self::Worker => formatter.write_str("feature.worker"),
        }
    }
}

pub fn validate_profile_execution_target(
    manifest: &WorkerManifest,
    target: ProfileExecutionTarget,
) -> Result<(), ProfileError> {
    if target == ProfileExecutionTarget::Workspace {
        return Ok(());
    }

    let feature = &manifest.feature;
    let mut requirements = BTreeSet::new();
    if feature.flow.enabled {
        requirements.insert(WorkspaceAuthorityRequirement::Flow);
    }
    // workdir_catalog is a WIP-only reference provider, not Workspace authority
    // or normal Tools. It must not prevent standalone Tools-mode launches.
    if feature.manage_workdir.enabled {
        requirements.insert(WorkspaceAuthorityRequirement::ManageWorkdir);
    }
    // Subject policy is Host-neutral. Only an already bound Backend snapshot
    // requires Workspace authority; a local Host supplies its own live capability.
    if feature.subjektiv.workspace_settings.is_some() {
        requirements.insert(WorkspaceAuthorityRequirement::Subjektiv);
    }
    if feature.merge_request.any() {
        requirements.insert(WorkspaceAuthorityRequirement::MergeRequest);
    }
    if feature.orchestration.enabled {
        requirements.insert(WorkspaceAuthorityRequirement::Orchestration);
    }
    if feature.ticket.enabled
        || feature.ticket.authoring
        || feature.ticket.thread
        || feature.ticket.intake
        || feature.ticket.workflow
        || feature.ticket.coordination_read
    {
        requirements.insert(WorkspaceAuthorityRequirement::Ticket);
    }
    if feature.worker.enabled {
        requirements.insert(WorkspaceAuthorityRequirement::Worker);
    }

    if requirements.is_empty() {
        Ok(())
    } else {
        Err(ProfileError::UnsupportedExecutionTarget {
            target,
            requirements: requirements.into_iter().collect(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProfileSource {
    Path {
        path: PathBuf,
    },
    Registry {
        source: ProfileRegistrySource,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<String>,
    },
    Archive {
        archive_id: String,
        source: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRegistryEntry {
    pub source: ProfileRegistrySource,
    pub name: String,
    pub path: Option<PathBuf>,
    pub provenance: String,
    pub description: Option<String>,
    pub is_default: bool,
    artifact: ProfileRegistryArtifact,
}

impl ProfileRegistryEntry {
    pub fn qualified_name(&self) -> String {
        format!("{}:{}", self.source, self.name)
    }

    fn path(
        source: ProfileRegistrySource,
        name: String,
        path: PathBuf,
        description: Option<String>,
    ) -> Self {
        let provenance = path.display().to_string();
        Self {
            source,
            name,
            path: Some(path.clone()),
            provenance,
            description,
            is_default: false,
            artifact: ProfileRegistryArtifact::Path(path),
        }
    }

    fn embedded(
        source: ProfileRegistrySource,
        name: &'static str,
        label: &'static str,
        provenance: String,
        description: Option<String>,
    ) -> Self {
        Self {
            source,
            name: name.to_string(),
            path: None,
            provenance,
            description,
            is_default: false,
            artifact: ProfileRegistryArtifact::Builtin { label },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProfileRegistryArtifact {
    Path(PathBuf),
    Builtin { label: &'static str },
}

#[derive(Debug, Clone, Default)]
pub struct ProfileRegistry {
    entries: Vec<ProfileRegistryEntry>,
    default: Option<ProfileDefault>,
}

impl ProfileRegistry {
    pub fn entries(&self) -> &[ProfileRegistryEntry] {
        &self.entries
    }
    pub fn default_entry(&self) -> Result<&ProfileRegistryEntry, ProfileError> {
        let default = self
            .default
            .as_ref()
            .ok_or(ProfileError::NoDefaultProfile)?;
        self.select_named(default.source, &default.name)
    }
    pub fn select(
        &self,
        selector: &ProfileSelector,
    ) -> Result<&ProfileRegistryEntry, ProfileError> {
        match selector {
            ProfileSelector::Path { .. } => Err(ProfileError::InvalidProfile(
                "path selectors are not registry entries".into(),
            )),
            ProfileSelector::Default => self.default_entry(),
            ProfileSelector::Named { source, name } => self.select_named(*source, name),
        }
    }
    fn select_named(
        &self,
        source: Option<ProfileRegistrySource>,
        name: &str,
    ) -> Result<&ProfileRegistryEntry, ProfileError> {
        let matches: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| entry.name == name && source.is_none_or(|s| s == entry.source))
            .collect();
        match matches.as_slice() {
            [entry] => Ok(*entry),
            [] => Err(ProfileError::ProfileNotFound {
                selector: source.map_or_else(|| name.to_string(), |s| format!("{s}:{name}")),
            }),
            _ => Err(ProfileError::AmbiguousProfileName {
                name: name.to_string(),
                matches: matches.iter().map(|entry| entry.qualified_name()).collect(),
            }),
        }
    }
    fn push_entry(&mut self, entry: ProfileRegistryEntry) {
        self.entries.push(entry);
    }
    fn set_default(&mut self, default: ProfileDefault) {
        self.default = Some(default);
    }
    fn mark_default_flags(&mut self) {
        let Some(default) = self.default.clone() else {
            return;
        };
        let Ok(default_entry) = self.select_named(default.source, &default.name) else {
            return;
        };
        let source = default_entry.source;
        let name = default_entry.name.clone();
        for entry in &mut self.entries {
            entry.is_default = entry.source == source && entry.name == name;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileDefault {
    source: Option<ProfileRegistrySource>,
    name: String,
}

#[derive(Debug, Clone)]
pub struct ProfileDiscovery {
    user_config: Option<PathBuf>,
    project_config: Option<PathBuf>,
}

impl ProfileDiscovery {
    pub fn user_settings() -> Self {
        Self {
            user_config: paths::user_profiles_path(),
            project_config: None,
        }
    }

    pub fn for_cwd(_cwd: &Path) -> Self {
        Self::user_settings()
    }
    pub fn with_sources(user_config: Option<PathBuf>, project_config: Option<PathBuf>) -> Self {
        Self {
            user_config,
            project_config,
        }
    }
    pub fn discover(&self) -> Result<ProfileRegistry, ProfileError> {
        let mut registry = ProfileRegistry::default();
        add_builtin_profiles(&mut registry);
        if let Some(path) = &self.user_config {
            load_profile_registry_file(&mut registry, ProfileRegistrySource::User, path)?;
        }
        if let Some(path) = &self.project_config {
            load_profile_registry_file(&mut registry, ProfileRegistrySource::Project, path)?;
        }
        registry.mark_default_flags();
        Ok(registry)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileManifestSnapshot {
    pub source: ProfileSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileMetadata>,
}

#[derive(Debug, Clone)]
pub struct ResolvedProfile {
    pub source: ProfileSource,
    pub profile: Option<ProfileMetadata>,
    pub manifest: WorkerManifest,
    pub manifest_snapshot: serde_json::Value,
    pub raw_artifact: serde_json::Value,
}

#[derive(Debug, Clone, Default)]
pub struct ProfileResolveOptions {
    pub worker_name: Option<String>,
}
impl ProfileResolveOptions {
    pub fn with_worker_name(name: impl Into<String>) -> Self {
        Self {
            worker_name: Some(name.into()),
        }
    }
}

/// Resolves a launch-time Manifest from a reusable Profile.
///
/// Names and concrete scope rules come from the launch context, not the Profile,
/// so reusing configuration for another Worker does not inherit the original
/// Worker's identity or path authority. Scope intent and configured secret references
/// are retained; input validation rejects runtime-bound fields and Manifest-style
/// authority rules.
///
/// Profiles resolve as values, not executable scripts. Omitted values use
/// [`crate::WorkerManifestConfig::resolution_defaults`], not an implicit builtin
/// parent role. Source-relative paths resolve against their own source before
/// Manifest conversion. [`ResolvedProfile`] keeps source values and the Manifest
/// snapshot separate, so restoration after launch need not reselect the current
/// Profile.
#[derive(Debug, Clone, Default)]
pub struct ProfileResolver {
    workspace_base: Option<PathBuf>,
}

impl ProfileResolver {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_workspace_base(mut self, workspace_base: impl Into<PathBuf>) -> Self {
        self.workspace_base = Some(workspace_base.into());
        self
    }
    pub fn resolve(
        &self,
        selector: &ProfileSelector,
        options: ProfileResolveOptions,
    ) -> Result<ResolvedProfile, ProfileError> {
        match selector {
            ProfileSelector::Path { path } => self.resolve_path(
                path,
                ProfileSource::Path {
                    path: absolutize(path)?,
                },
                options,
            ),
            ProfileSelector::Named { .. } | ProfileSelector::Default => {
                let registry = ProfileDiscovery::user_settings().discover()?;
                self.resolve_from_registry(selector, &registry, options)
            }
        }
    }

    pub fn resolve_for_target(
        &self,
        selector: &ProfileSelector,
        options: ProfileResolveOptions,
        target: ProfileExecutionTarget,
    ) -> Result<ResolvedProfile, ProfileError> {
        let resolved = self.resolve(selector, options)?;
        validate_profile_execution_target(&resolved.manifest, target)?;
        Ok(resolved)
    }
    /// Resolve a registry/default selector against an already-discovered
    /// registry. Callers such as SubWorkerSpawn use this to bind discovery to the
    /// Worker's cwd instead of the process current directory.
    pub fn resolve_from_registry(
        &self,
        selector: &ProfileSelector,
        registry: &ProfileRegistry,
        options: ProfileResolveOptions,
    ) -> Result<ResolvedProfile, ProfileError> {
        match selector {
            ProfileSelector::Path { .. } => Err(ProfileError::InvalidProfile(
                "path selectors are not registry entries".into(),
            )),
            ProfileSelector::Named { .. } | ProfileSelector::Default => {
                let entry = registry.select(selector)?.clone();
                let source = ProfileSource::Registry {
                    source: entry.source,
                    name: entry.name.clone(),
                    path: entry.path.as_deref().map(absolutize).transpose()?,
                    provenance: (entry.path.is_none()).then(|| entry.provenance.clone()),
                };
                self.resolve_registry_entry(&entry, source, options)
            }
        }
    }

    fn resolve_registry_entry(
        &self,
        entry: &ProfileRegistryEntry,
        source: ProfileSource,
        options: ProfileResolveOptions,
    ) -> Result<ResolvedProfile, ProfileError> {
        match &entry.artifact {
            ProfileRegistryArtifact::Path(path) => self.resolve_path(path, source, options),
            ProfileRegistryArtifact::Builtin { label } => {
                self.resolve_builtin_profile(label, source, options)
            }
        }
    }

    fn resolve_path(
        &self,
        path: &Path,
        source: ProfileSource,
        options: ProfileResolveOptions,
    ) -> Result<ResolvedProfile, ProfileError> {
        let absolute_path = absolutize(path)?;
        let profile_dir = absolute_path
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| ProfileError::InvalidPath {
                path: absolute_path.clone(),
                message: "profile path has no parent directory".into(),
            })?;
        let profile_dir = canonicalize_existing_dir(&profile_dir)?;
        let workspace_base = absolutize(
            self.workspace_base
                .as_deref()
                .unwrap_or_else(|| Path::new(".")),
        )?;
        let raw_artifact = read_profile_artifact_file(&absolute_path)?;
        resolve_profile_value(
            source,
            &profile_dir,
            &workspace_base,
            options,
            raw_artifact.clone(),
            raw_artifact,
        )
    }

    fn resolve_builtin_profile(
        &self,
        label: &'static str,
        source: ProfileSource,
        options: ProfileResolveOptions,
    ) -> Result<ResolvedProfile, ProfileError> {
        let workspace_base = absolutize(
            self.workspace_base
                .as_deref()
                .unwrap_or_else(|| Path::new(".")),
        )?;
        let raw_artifact = resolve_builtin_profile_artifact(label)?.ok_or_else(|| {
            ProfileError::InvalidProfile(format!("unknown builtin profile artifact `{label}`"))
        })?;
        resolve_profile_value(
            source,
            &workspace_base,
            &workspace_base,
            options,
            raw_artifact.clone(),
            raw_artifact,
        )
    }
}

fn resolve_profile_value(
    source: ProfileSource,
    profile_dir: &Path,
    workspace_base: &Path,
    options: ProfileResolveOptions,
    value: serde_json::Value,
    raw_artifact: serde_json::Value,
) -> Result<ResolvedProfile, ProfileError> {
    if !workspace_base.is_absolute() {
        return Err(ProfileError::InvalidPath {
            path: workspace_base.to_path_buf(),
            message: "profile workspace base must be absolute".into(),
        });
    }
    reject_manifest_shaped_profile(&value)?;
    let profile: ProfileConfig = serde_json::from_value(value.clone())
        .map_err(|source| ProfileError::ProfileDeserialize { source })?;
    validate_profile_paths(&profile)?;
    let worker_name = options
        .worker_name
        .ok_or(ProfileError::MissingRuntimeWorkerName)?;
    let profile_meta = Some(ProfileMetadata {
        name: profile.slug.clone().or_else(|| source_name(&source)),
        description: profile.description.clone(),
        format: Some(PROFILE_FORMAT_V1.to_string()),
    });
    let compaction = profile_compaction_to_partial(profile.compaction, &profile.model)?;
    let (model, engine) = profile
        .engine
        .unwrap_or_default()
        .into_parts(profile.model.unwrap_or_default())
        .map_err(|message| ProfileError::InvalidProfile(message.into()))?;
    let config = WorkerManifestConfig {
        worker: WorkerMetaConfig {
            name: Some(worker_name),
            mode: profile.worker.and_then(|worker| worker.mode),
        },
        model,
        engine,
        scope: profile_scope_to_config(profile.scope, workspace_base)?,
        delegation_scope: profile_delegation_scope_to_config(
            profile.delegation_scope,
            workspace_base,
        )?,
        session: profile.session,
        feature: profile.feature,
        mcp: profile.mcp,
        plugins: profile.plugins,
        compaction,
        web: profile.web,
        skills: profile.skills,
    };
    let config =
        WorkerManifestConfig::resolution_defaults().merge(config.resolve_paths(profile_dir));
    let mut manifest = WorkerManifest::try_from(config).map_err(ProfileError::ManifestResolve)?;
    manifest.profile = Some(ProfileManifestSnapshot {
        source: source.clone(),
        profile: profile_meta.clone(),
    });
    let manifest_snapshot =
        serde_json::to_value(&manifest).map_err(ProfileError::SnapshotSerialize)?;
    Ok(ResolvedProfile {
        source,
        profile: profile_meta,
        manifest,
        manifest_snapshot,
        raw_artifact,
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(config_schema_derive::ConfigSchema)]
struct ProfileConfig {
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    worker: Option<ProfileWorkerConfig>,
    #[serde(default)]
    model: Option<ModelManifest>,
    #[serde(default)]
    #[config_schema(as_type = "EngineManifestConfig")]
    engine: Option<crate::EngineInput<EngineManifestConfig>>,
    #[serde(default)]
    scope: Option<ProfileScopeConfig>,
    #[serde(default)]
    delegation_scope: Option<ProfileScopeConfig>,
    #[serde(default)]
    session: Option<SessionConfigPartial>,
    #[serde(default)]
    feature: FeatureConfigPartial,
    #[serde(default)]
    mcp: McpConfig,
    #[serde(default)]
    plugins: Option<crate::PluginProfileConfig>,
    #[serde(default)]
    #[config_schema(as_type = "ProfileCompactionSchema")]
    compaction: Option<serde_json::Value>,
    #[serde(default)]
    web: Option<WebConfig>,
    #[serde(default)]
    skills: Option<SkillsConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(config_schema_derive::ConfigSchema)]
struct ProfileWorkerConfig {
    #[serde(default)]
    mode: Option<crate::WorkerMode>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ProfileScopeConfig {
    Table(ProfileScopeTable),
    String(ProfileScopeIntent),
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(config_schema_derive::ConfigSchema)]
struct ProfileScopeTable {
    intent: ProfileScopeIntent,
    #[serde(default)]
    deny_write: Vec<PathBuf>,
    #[serde(default)]
    symlink_policy: SymlinkPolicy,
}
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(config_schema_derive::ConfigSchema)]
enum ProfileScopeIntent {
    WorkspaceRead,
    WorkspaceWrite,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(config_schema_derive::ConfigSchema)]
struct RatioCompaction {
    #[allow(dead_code)]
    kind: String,
    #[serde(default)]
    threshold: Option<f64>,
    #[serde(default, alias = "request")]
    request_threshold: Option<f64>,
    #[serde(default, alias = "worker")]
    worker_context_max_tokens: Option<f64>,
}

/// Generate the editor's shape from the same declarations used to decode Profiles.
/// The storage envelope remains independent: it deliberately stores partial values.
pub fn profile_authoring_schema_source() -> String {
    use crate::config_schema::ConfigSchema;
    let envelope = include_str!("../../../resources/config-schema/profile.dcdl");
    let slot = "profile = { ...Unknown };";
    assert_eq!(
        envelope.matches(slot).count(),
        1,
        "storage schema must contain one Profile value slot"
    );
    envelope.replacen(
        slot,
        &format!(
            "profile = {};",
            crate::config_schema::source(ProfileConfig::config_schema())
        ),
        1,
    )
}

impl crate::config_schema::ConfigSchema for ProfileScopeConfig {
    fn config_schema() -> decodal::Value {
        // String or table, with the table exposed as a completion hint only.
        decodal::Value::unknown()
            .default(ProfileScopeTable::config_schema())
            .expect("scope completion hint is a valid default")
    }
}

struct ProfileCompactionSchema;
impl crate::config_schema::ConfigSchema for ProfileCompactionSchema {
    fn config_schema() -> decodal::Value {
        crate::config_schema::merge_shapes([
            crate::CompactionConfigPartial::config_schema(),
            RatioCompaction::config_schema(),
        ])
    }
}

#[derive(Debug, Deserialize)]
struct ProfileRegistryDocument {
    #[serde(default)]
    default: Option<String>,
    #[serde(default, alias = "entries")]
    profile: BTreeMap<String, ProfileEntryConfig>,
}
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ProfileEntryConfig {
    Path(String),
    Table {
        path: PathBuf,
        #[serde(default)]
        description: Option<String>,
    },
}
impl ProfileEntryConfig {
    fn into_parts(self) -> (PathBuf, Option<String>) {
        match self {
            Self::Path(path) => (PathBuf::from(path), None),
            Self::Table { path, description } => (path, description),
        }
    }
}

fn load_profile_registry_file(
    registry: &mut ProfileRegistry,
    source: ProfileRegistrySource,
    path: &Path,
) -> Result<(), ProfileError> {
    if !path.exists() {
        return Ok(());
    }
    let content = std::fs::read_to_string(path).map_err(|source| ProfileError::ConfigRead {
        path: path.to_path_buf(),
        source,
    })?;
    let config: ProfileRegistryDocument =
        toml::from_str(&content).map_err(|source| ProfileError::ConfigParse {
            path: path.to_path_buf(),
            source,
        })?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    for (name, entry_config) in config.profile {
        let (entry_path, description) = entry_config.into_parts();
        registry.push_entry(ProfileRegistryEntry::path(
            source,
            name,
            join_if_relative(base, &entry_path),
            description,
        ));
    }
    if let Some(default) = config.default {
        let (default_source, default_name) = parse_profile_ref(&default);
        registry.set_default(ProfileDefault {
            source: default_source.or(Some(source)),
            name: default_name,
        });
    }
    Ok(())
}

fn add_builtin_profiles(registry: &mut ProfileRegistry) {
    let catalog = builtin_profile_catalog_snapshot();
    let digest = catalog.digest();
    for profile in builtin_profile_entrypoints() {
        let label = profile
            .selector
            .expect("built-in Profile entrypoint must have a selector");
        let name = label
            .strip_prefix("builtin:")
            .expect("built-in Profile selector must be source-qualified");
        registry.push_entry(ProfileRegistryEntry::embedded(
            ProfileRegistrySource::Builtin,
            name,
            label,
            format!("{}#{digest}", profile.path),
            Some(profile.description.into()),
        ));
    }
    registry.set_default(ProfileDefault {
        source: Some(ProfileRegistrySource::Builtin),
        name: BUILTIN_DEFAULT_PROFILE
            .strip_prefix("builtin:")
            .expect("built-in default selector must be source-qualified")
            .to_owned(),
    });
}

fn parse_profile_ref(raw: &str) -> (Option<ProfileRegistrySource>, String) {
    if let Some((prefix, name)) = raw.split_once(':')
        && let Some(source) = ProfileRegistrySource::parse(prefix)
    {
        return (Some(source), name.to_string());
    }
    (None, raw.to_string())
}

fn read_profile_artifact_file(path: &Path) -> Result<serde_json::Value, ProfileError> {
    let content = std::fs::read_to_string(path).map_err(|source| ProfileError::ConfigRead {
        path: path.to_path_buf(),
        source,
    })?;
    match path.extension().and_then(|s| s.to_str()) {
        Some("json") => serde_json::from_str(&content)
            .map_err(|source| ProfileError::ProfileDeserialize { source }),
        Some("toml") => {
            let value: toml::Value =
                toml::from_str(&content).map_err(|source| ProfileError::ConfigParse {
                    path: path.to_path_buf(),
                    source,
                })?;
            serde_json::to_value(value).map_err(ProfileError::SnapshotSerialize)
        }
        other => Err(ProfileError::UnsupportedProfileType {
            path: path.to_path_buf(),
            message: format!(
                "unsupported profile extension {}; Profiles must be .json or .toml artifacts",
                other.map_or("<none>".to_string(), |s| format!(".{s}"))
            ),
        }),
    }
}

fn reject_manifest_shaped_profile(value: &serde_json::Value) -> Result<(), ProfileError> {
    let Some(map) = value.as_object() else {
        return Err(ProfileError::InvalidProfile(
            "Profile artifact must be an object".into(),
        ));
    };
    for key in ["manifest", "config"] {
        if map.contains_key(key) {
            return Err(ProfileError::InvalidProfile(format!(
                "field `{key}` is a complete Manifest artifact boundary and is not allowed in reusable Profiles; use --manifest for complete Manifests"
            )));
        }
    }
    if let Some(worker) = map.get("worker") {
        let Some(worker) = worker.as_object() else {
            return Err(ProfileError::InvalidProfile(
                "field `worker` must be an object containing only reusable `mode` policy".into(),
            ));
        };
        if worker.contains_key("name") {
            return Err(ProfileError::InvalidProfile("field `worker.name` is runtime-bound and is not allowed in reusable Profiles; pass the Worker name via CLI/TUI runtime inputs".into()));
        }
    }
    if let Some(scope) = map.get("scope").and_then(|v| v.as_object()) {
        for key in ["allow", "deny"] {
            if scope.contains_key(key) {
                return Err(ProfileError::InvalidProfile(format!(
                    "field `scope.{key}` grants concrete authority and is not allowed in reusable Profiles; use profile scope intents"
                )));
            }
        }
    }
    Ok(())
}

fn validate_profile_paths(profile: &ProfileConfig) -> Result<(), ProfileError> {
    if let Some(model) = &profile.model {
        reject_absolute_auth_file(&model.auth, "model.auth.file")?;
    }
    if let Some(compaction) = &profile.compaction
        && let Some(model) = compaction.get("model")
    {
        let model: ModelManifest = serde_json::from_value(model.clone())
            .map_err(|source| ProfileError::ProfileDeserialize { source })?;
        reject_absolute_auth_file(&model.auth, "compaction.model.auth.file")?;
    }
    if let Some(skills) = &profile.skills {
        for dir in &skills.directories {
            if dir.is_absolute() {
                return Err(ProfileError::InvalidProfile(
                    "field `skills.directories` must be profile-relative in reusable Profiles"
                        .into(),
                ));
            }
        }
    }
    for server in &profile.mcp.stdio_servers {
        if let Some(McpStdioCwdPolicy::Path { path }) = &server.cwd
            && path.is_absolute()
        {
            return Err(ProfileError::InvalidProfile(
                "field `mcp.stdio_server.cwd.path` must be profile-relative in reusable Profiles"
                    .into(),
            ));
        }
    }
    Ok(())
}
fn reject_absolute_auth_file(
    auth: &Option<AuthRef>,
    field: &'static str,
) -> Result<(), ProfileError> {
    if let Some(AuthRef::ApiKey { file: Some(file) }) = auth
        && file.is_absolute()
    {
        return Err(ProfileError::InvalidProfile(format!(
            "field `{field}` is a resolved path and is not allowed in reusable Profiles"
        )));
    }
    Ok(())
}
fn profile_scope_to_config(
    scope: Option<ProfileScopeConfig>,
    workspace_base: &Path,
) -> Result<ScopeConfig, ProfileError> {
    profile_scope_intent_to_config(scope, workspace_base, None, "scope")
}

fn profile_delegation_scope_to_config(
    scope: Option<ProfileScopeConfig>,
    workspace_base: &Path,
) -> Result<ScopeConfig, ProfileError> {
    profile_scope_intent_to_config(scope, workspace_base, None, "delegation_scope")
}

fn profile_scope_intent_to_config(
    scope: Option<ProfileScopeConfig>,
    workspace_base: &Path,
    default_intent: Option<ProfileScopeIntent>,
    field: &'static str,
) -> Result<ScopeConfig, ProfileError> {
    let (intent, deny_write, symlink_policy) = match scope {
        Some(ProfileScopeConfig::Table(table)) => {
            (Some(table.intent), table.deny_write, table.symlink_policy)
        }
        Some(ProfileScopeConfig::String(intent)) => {
            (Some(intent), Vec::new(), SymlinkPolicy::default())
        }
        None => (default_intent, Vec::new(), SymlinkPolicy::default()),
    };
    let Some(intent) = intent else {
        return Ok(ScopeConfig::default());
    };
    let permission = match intent {
        ProfileScopeIntent::WorkspaceRead => Permission::Read,
        ProfileScopeIntent::WorkspaceWrite => Permission::Write,
    };
    let mut deny = Vec::new();
    for path in deny_write {
        if path.is_absolute() {
            return Err(ProfileError::InvalidProfile(format!(
                "field `{field}.deny_write` must be workspace-relative in reusable Profiles"
            )));
        }
        deny.push(ScopeRule {
            target: workspace_base.join(path),
            permission: Permission::Write,
            recursive: true,
            symlink_policy: Default::default(),
        });
    }
    Ok(ScopeConfig {
        allow: vec![ScopeRule {
            target: workspace_base.to_path_buf(),
            permission,
            recursive: true,
            symlink_policy,
        }],
        deny,
    })
}
fn profile_compaction_to_partial(
    value: Option<serde_json::Value>,
    model: &Option<ModelManifest>,
) -> Result<Option<CompactionConfigPartial>, ProfileError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(kind) = value.get("kind").and_then(|v| v.as_str()) else {
        return serde_json::from_value(value)
            .map(Some)
            .map_err(|source| ProfileError::ProfileDeserialize { source });
    };
    match kind {
        "tokens" => {
            let mut obj = value.as_object().cloned().unwrap_or_default();
            obj.remove("kind");
            serde_json::from_value(serde_json::Value::Object(obj))
                .map(Some)
                .map_err(|source| ProfileError::ProfileDeserialize { source })
        }
        "ratio" => {
            let ratio: RatioCompaction = serde_json::from_value(value)
                .map_err(|source| ProfileError::ProfileDeserialize { source })?;
            let context = model_context_window(model.as_ref()).ok_or_else(|| ProfileError::InvalidProfile("compact.ratio requires model.context_window/max_context_window or a known model ref; use compact.tokens for explicit token values".into()))?;
            Ok(Some(CompactionConfigPartial {
                threshold: ratio.threshold.map(|r| ratio_tokens(context, r)),
                request_threshold: ratio.request_threshold.map(|r| ratio_tokens(context, r)),
                worker_context_max_tokens: ratio
                    .worker_context_max_tokens
                    .map(|r| ratio_tokens(context, r)),
                ..Default::default()
            }))
        }
        other => Err(ProfileError::InvalidProfile(format!(
            "unknown compaction helper kind `{other}`"
        ))),
    }
}
fn ratio_tokens(context: u64, ratio: f64) -> u64 {
    ((context as f64) * ratio).floor() as u64
}
fn model_context_window(model: Option<&ModelManifest>) -> Option<u64> {
    let model = model?;
    if let Some(max) = model.max_context_window {
        return Some(model.context_window.map_or(max, |ctx| ctx.min(max)));
    }
    if let Some(ctx) = model.context_window {
        return Some(ctx);
    }
    builtin_model_context_window(model.ref_.as_deref()?)
}
fn builtin_model_context_window(reference: &str) -> Option<u64> {
    let (provider, model_id) = reference.split_once('/')?;
    let parsed: toml::Value = toml::from_str(BUILTIN_MODEL_CATALOG).ok()?;
    for entry in parsed.get("model")?.as_array()? {
        let table = entry.as_table()?;
        if table.get("provider")?.as_str()? == provider && table.get("id")?.as_str()? == model_id {
            let context = table.get("context_window")?.as_integer()? as u64;
            let max = table
                .get("max_context_window")
                .and_then(|v| v.as_integer())
                .map(|v| v as u64);
            return Some(max.map_or(context, |max| context.min(max)));
        }
    }
    None
}
fn source_name(source: &ProfileSource) -> Option<String> {
    match source {
        ProfileSource::Path { path } => path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string),
        ProfileSource::Registry { name, .. } => Some(name.clone()),
        ProfileSource::Archive { source, .. } => Path::new(source)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string),
    }
}
fn canonicalize_existing_dir(path: &Path) -> Result<PathBuf, ProfileError> {
    path.canonicalize()
        .map_err(|source| ProfileError::CommandIo {
            path: path.to_path_buf(),
            source,
        })
}
fn absolutize(path: &Path) -> Result<PathBuf, ProfileError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|source| ProfileError::CommandIo {
                path: PathBuf::from("."),
                source,
            })?
            .join(path))
    }
}
fn join_if_relative(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

pub fn resolve_profile_artifact(
    source: ProfileSource,
    base_dir: &Path,
    raw_artifact: serde_json::Value,
) -> Result<ResolvedProfile, ProfileError> {
    resolve_profile_artifact_value(raw_artifact, source, base_dir, "artifact-worker")
}

pub fn resolve_profile_artifact_value(
    raw_artifact: serde_json::Value,
    source: ProfileSource,
    base_dir: &Path,
    worker_name: &str,
) -> Result<ResolvedProfile, ProfileError> {
    resolve_profile_value(
        source,
        base_dir,
        base_dir,
        ProfileResolveOptions::with_worker_name(worker_name),
        raw_artifact.clone(),
        raw_artifact,
    )
}

#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    #[error("invalid profile path {}: {message}", .path.display())]
    InvalidPath { path: PathBuf, message: String },
    #[error("unsupported profile type {}: {message}", .path.display())]
    UnsupportedProfileType { path: PathBuf, message: String },
    #[error("failed to access profile path {}: {source}", .path.display())]
    CommandIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read profile registry config {}: {source}", .path.display())]
    ConfigRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse profile registry config {}: {source}", .path.display())]
    ConfigParse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("failed to evaluate built-in Profile `{selector}`: {message}")]
    BuiltinProfileEvaluation { selector: String, message: String },
    #[error("Profile requires unsupported {target} launch authorities: {requirements:?}")]
    UnsupportedExecutionTarget {
        target: ProfileExecutionTarget,
        requirements: Vec<WorkspaceAuthorityRequirement>,
    },
    #[error("no default profile is configured")]
    NoDefaultProfile,
    #[error("profile resolution requires an explicit runtime Worker name")]
    MissingRuntimeWorkerName,
    #[error("profile not found: {selector}")]
    ProfileNotFound { selector: String },
    #[error("ambiguous profile name `{name}`; use a source-qualified selector such as {matches:?}")]
    AmbiguousProfileName { name: String, matches: Vec<String> },
    #[error("invalid Profile artifact: {0}")]
    InvalidProfile(String),
    #[error("failed to decode Profile: {source}")]
    ProfileDeserialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to resolve Profile into Manifest: {0}")]
    ManifestResolve(#[source] ResolveError),
    #[error("failed to serialize resolved manifest snapshot: {0}")]
    SnapshotSerialize(#[source] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ReasoningControl, ReasoningEffort, SchemeKind};
    use tempfile::TempDir;

    fn write_profile(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn profile_rejects_retired_objective_feature() {
        let tmp = TempDir::new().unwrap();
        let error = resolve_profile_artifact_value(
            serde_json::json!({"feature": {"objective": {"enabled": true}}}),
            ProfileSource::Registry {
                source: ProfileRegistrySource::Builtin,
                name: "test".into(),
                path: None,
                provenance: None,
            },
            tmp.path(),
            "test-worker",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("unknown field `objective`"),
            "{error}"
        );
        assert!(!profile_authoring_schema_source().contains("objective"));
    }

    #[test]
    fn parse_cli_preserves_paths_and_source_qualified_names() {
        assert!(matches!(
            ProfileSelector::parse_cli("./coder.toml"),
            ProfileSelector::Path { .. }
        ));
        assert_eq!(
            ProfileSelector::parse_cli("project:coder"),
            ProfileSelector::source_named(ProfileRegistrySource::Project, "coder")
        );
        assert_eq!(
            ProfileSelector::parse_cli("coder"),
            ProfileSelector::named("coder")
        );
        assert_eq!(
            ProfileSelector::parse_cli("default"),
            ProfileSelector::Default
        );
    }
    #[test]
    fn builtin_default_is_explicit_registry_authority() {
        let registry = ProfileDiscovery::with_sources(None, None)
            .discover()
            .unwrap();
        let default = registry.default_entry().unwrap();
        assert_eq!(default.source, ProfileRegistrySource::Builtin);
        assert_eq!(default.name, "default");
        assert_eq!(default.qualified_name(), BUILTIN_DEFAULT_PROFILE);
        assert!(default.is_default);
        assert!(
            default
                .provenance
                .starts_with("profiles/default.dcdl#sha256:")
        );
        assert_eq!(registry.select(&ProfileSelector::Default).unwrap(), default);
    }
    #[test]
    fn builtin_role_profiles_are_registered_and_resolve() {
        let tmp = TempDir::new().unwrap();
        let registry = ProfileDiscovery::with_sources(None, None)
            .discover()
            .unwrap();
        assert!(!registry.entries().is_empty());
        for entry in registry.entries() {
            assert_eq!(entry.source, ProfileRegistrySource::Builtin);
            assert_eq!(entry.path, None);

            let resolved = ProfileResolver::new()
                .with_workspace_base(tmp.path())
                .resolve(
                    &ProfileSelector::source_named(
                        ProfileRegistrySource::Builtin,
                        entry.name.as_str(),
                    ),
                    ProfileResolveOptions::with_worker_name("role-worker"),
                )
                .unwrap();
            assert_eq!(resolved.manifest.worker.name, "role-worker");
            crate::model_catalog::resolve_with_catalogs(
                &resolved.manifest.model,
                &crate::model_catalog::load_builtin_providers().unwrap(),
                &crate::model_catalog::load_builtin_models().unwrap(),
            )
            .unwrap_or_else(|err| {
                panic!(
                    "builtin profile {} has an unresolved model: {err}",
                    entry.name
                )
            });
            if matches!(
                entry.name.as_str(),
                "job" | "standalone-subjektiv-consolidation"
            ) {
                assert_eq!(
                    resolved.manifest.model.reasoning,
                    Some(ReasoningControl::Effort(ReasoningEffort::Medium))
                );
                assert!(resolved.manifest.compaction.is_none());
                assert!(resolved.manifest.scope.allow.is_empty());
                assert!(resolved.manifest.delegation_scope.allow.is_empty());
                assert_eq!(
                    resolved.manifest.engine.instruction,
                    if entry.name == "job" {
                        "internal.job_system"
                    } else {
                        "internal.subjektiv_memory_consolidation_system"
                    }
                );
                continue;
            }
        }
    }

    #[test]
    fn builtin_profiles_inherit_sol_or_explicitly_select_astra() {
        let tmp = TempDir::new().unwrap();
        let registry = ProfileDiscovery::with_sources(None, None)
            .discover()
            .unwrap();
        let resolver = ProfileResolver::new().with_workspace_base(tmp.path());
        let providers = crate::model_catalog::load_builtin_providers().unwrap();
        let models = crate::model_catalog::load_builtin_models().unwrap();
        let builtin = |name| ProfileSelector::source_named(ProfileRegistrySource::Builtin, name);
        for (selector, expected_model) in [
            (ProfileSelector::Default, "gpt-6.2-sol"),
            (builtin("coder"), "gpt-6.2-sol"),
            (builtin("intake"), "gpt-6.2-sol"),
            (builtin("orchestrator"), "gpt-6.2-sol"),
            (builtin("ticket-worker"), "gpt-6.2-sol"),
            (builtin("reviewer"), "gpt-6.3-astra"),
            (builtin("standalone"), "gpt-6.3-astra"),
            (builtin("standalone-subjektiv"), "gpt-6.3-astra"),
            (builtin("async-chat"), "gpt-6.3-astra"),
            (builtin("companion"), "gpt-6.3-astra"),
        ] {
            let resolved = resolver
                .resolve_from_registry(
                    &selector,
                    &registry,
                    ProfileResolveOptions::with_worker_name("new-worker"),
                )
                .unwrap();
            let config = crate::model_catalog::resolve_with_catalogs(
                &resolved.manifest.model,
                &providers,
                &models,
            )
            .unwrap();
            assert_eq!(config.model_id, expected_model, "{selector:?}");
            assert_eq!(config.auth, AuthRef::CodexOAuth);
            assert_eq!(config.scheme, SchemeKind::OpenaiResponses);
            assert_eq!(config.context_window, 272_000);
            assert_eq!(
                config.reasoning,
                Some(ReasoningControl::Effort(ReasoningEffort::High))
            );
            let compaction = resolved.manifest.compaction.unwrap();
            assert_eq!(
                compaction.model.unwrap().ref_.as_deref(),
                Some("codex-oauth/gpt-6-luna")
            );
            assert!(compaction.request_threshold.unwrap() < config.context_window);
        }
    }

    #[test]
    fn saved_profile_and_manifest_model_selections_do_not_follow_builtin_default() {
        let tmp = TempDir::new().unwrap();
        let path = write_profile(
            tmp.path(),
            "saved.toml",
            "[model]\nref = \"codex-oauth/gpt-6.1-sol\"\n",
        );
        let before = std::fs::read(&path).unwrap();
        let resolved = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &ProfileSelector::path(&path),
                ProfileResolveOptions::with_worker_name("saved-worker"),
            )
            .unwrap();
        let bytes = serde_json::to_vec(&resolved.manifest).unwrap();
        let restored: WorkerManifest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            restored.model.ref_.as_deref(),
            Some("codex-oauth/gpt-6.1-sol")
        );
        let config = crate::model_catalog::resolve_with_catalogs(
            &restored.model,
            &crate::model_catalog::load_builtin_providers().unwrap(),
            &crate::model_catalog::load_builtin_models().unwrap(),
        )
        .unwrap();
        assert_eq!(config.model_id, "gpt-6.1-sol");
        assert_eq!(config.reasoning, None);
        assert_eq!(config.auth, AuthRef::CodexOAuth);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn builtin_drive_activation_is_workspace_role_specific_and_excludes_jobs() {
        // Production DCDL imports are the policy boundary: changing the shared
        // base must not accidentally activate Drive in a read-only Job/Reviewer.
        let tmp = TempDir::new().unwrap();
        let registry = ProfileDiscovery::with_sources(None, None)
            .discover()
            .unwrap();
        for entry in registry.entries() {
            let resolved = ProfileResolver::new()
                .with_workspace_base(tmp.path())
                .resolve(
                    &ProfileSelector::source_named(ProfileRegistrySource::Builtin, &entry.name),
                    ProfileResolveOptions::with_worker_name("drive-profile-worker"),
                )
                .unwrap();
            let expected = matches!(
                entry.name.as_str(),
                "default"
                    | "ticket-worker"
                    | "coder"
                    | "companion"
                    | "intake"
                    | "orchestrator"
                    | "async-chat"
            );
            assert_eq!(
                resolved.manifest.feature.drive.enabled, expected,
                "{}",
                entry.name
            );
        }
    }

    #[test]
    fn ticket_worker_profile_enables_work_reporting_without_authoring_or_integration() {
        let tmp = TempDir::new().unwrap();
        let registry = ProfileDiscovery::with_sources(None, None)
            .discover()
            .unwrap();
        let selector = ProfileSelector::parse_cli("builtin:ticket-worker");
        assert_eq!(
            registry.select(&selector).unwrap().qualified_name(),
            "builtin:ticket-worker"
        );
        let manifest = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &selector,
                ProfileResolveOptions::with_worker_name("ticket-worker"),
            )
            .unwrap()
            .manifest;

        assert_eq!(manifest.engine.instruction, "role.ticket_worker");
        // enabled supplies ShowTicket; thread supplies TicketComment,
        // TicketCaseUpdate without broad workflow access.
        let feature = &manifest.feature;
        assert!(feature.ticket.enabled);
        assert!(feature.ticket.thread);
        assert!(!feature.ticket.authoring);
        assert!(!feature.ticket.intake);
        assert!(!feature.ticket.workflow);
        assert!(!feature.merge_request.show);
        assert!(!feature.merge_request.open);
        assert!(!feature.merge_request.review);
        assert!(!feature.orchestration.enabled);
    }

    #[test]
    fn ticket_worker_profile_inherits_default_without_flow_or_workdir_management() {
        let tmp = TempDir::new().unwrap();
        let resolve = |selector| {
            ProfileResolver::new()
                .with_workspace_base(tmp.path())
                .resolve(
                    &ProfileSelector::parse_cli(selector),
                    ProfileResolveOptions::with_worker_name("ticket-worker"),
                )
                .unwrap()
                .manifest
        };
        let default = resolve("builtin:default");
        let worker = resolve("builtin:ticket-worker");

        assert_eq!(worker.model, default.model);
        assert_eq!(worker.scope.allow, default.scope.allow);
        assert_eq!(worker.scope.deny, default.scope.deny);
        assert_eq!(
            worker.delegation_scope.allow,
            default.delegation_scope.allow
        );
        assert_eq!(worker.delegation_scope.deny, default.delegation_scope.deny);
        assert!(worker.feature.task.enabled);
        assert!(worker.feature.web.enabled);
        assert!(worker.feature.image.enabled);
        assert!(worker.feature.sub_worker.enabled);
        assert!(!worker.feature.flow.enabled);
        assert!(!worker.feature.manage_workdir.enabled);
        assert!(!worker.feature.worker.enabled);
        assert!(!worker.feature.subjektiv.profile.enabled);
    }

    #[test]
    fn builtin_workspace_profiles_enable_subjektiv_for_subject_work() {
        let tmp = TempDir::new().unwrap();
        let resolve = |name: &str| {
            ProfileResolver::new()
                .with_workspace_base(tmp.path())
                .resolve(
                    &ProfileSelector::source_named(ProfileRegistrySource::Builtin, name),
                    ProfileResolveOptions::with_worker_name(format!("{name}-worker")),
                )
                .unwrap()
                .manifest
        };

        for name in ["coder", "companion", "intake", "reviewer", "orchestrator"] {
            let manifest = resolve(name);
            assert!(
                manifest.feature.subjektiv.profile.enabled,
                "{name} must enable subjektiv"
            );
            assert!(
                manifest.feature.subjektiv.profile.extraction.enabled,
                "{name} must enable subject extraction"
            );
        }

        for name in ["default", "standalone", "backend-job"] {
            let manifest = resolve(name);
            assert!(!manifest.feature.subjektiv.profile.enabled, "{name}");
        }
    }

    #[test]
    fn subjektiv_memory_consolidation_profile_is_lifecycle_and_capability_isolated() {
        let tmp = TempDir::new().unwrap();
        let resolved = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &ProfileSelector::source_named(
                    ProfileRegistrySource::Builtin,
                    "subjektiv-memory-consolidation",
                ),
                ProfileResolveOptions::with_worker_name("subject-consolidator"),
            )
            .unwrap();
        let manifest = resolved.manifest;
        let feature = &manifest.feature;

        assert!(feature.subjektiv.profile.enabled);
        assert!(!feature.subjektiv.profile.extraction.enabled);
        assert!(!feature.task.enabled);
        assert!(!feature.web.enabled);
        assert!(!feature.image.enabled);
        assert!(!feature.sub_worker.enabled);
        assert!(!feature.flow.enabled);
        assert!(!feature.worker.enabled);
        assert!(!feature.worker.direct_spawn);
        assert!(!feature.workspace_worker_discovery.enabled);
        assert!(!feature.manage_workdir.enabled);
        assert!(!feature.ticket.enabled);
        assert!(!feature.ticket.authoring);
        assert!(!feature.ticket.thread);
        assert!(!feature.ticket.intake);
        assert!(!feature.ticket.workflow);
        assert!(!feature.merge_request.show);
        assert!(!feature.merge_request.open);
        assert!(!feature.merge_request.review);
        assert!(!feature.orchestration.enabled);
        assert_eq!(
            manifest.web.as_ref().and_then(|web| web.enabled),
            Some(false)
        );
    }

    #[test]
    fn profile_rejects_removed_workspace_memory() {
        let tmp = TempDir::new().unwrap();
        for memory in [
            serde_json::json!({}),
            serde_json::json!({"enabled": false}),
            serde_json::json!({"enabled": true, "staging_tools": true}),
            serde_json::json!({"profile": {"enabled": false}}),
            serde_json::Value::Null,
        ] {
            let error = resolve_profile_artifact_value(
                serde_json::json!({"feature": {"memory": memory}}),
                ProfileSource::Registry {
                    source: ProfileRegistrySource::Builtin,
                    name: "test".to_string(),
                    path: None,
                    provenance: None,
                },
                tmp.path(),
                "test-worker",
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("unknown field `memory`"),
                "{error}"
            );
        }
    }

    #[test]
    fn profile_rejects_subjektiv_snapshot_authority_fields() {
        let tmp = TempDir::new().unwrap();
        for (field, value) in [
            ("workspace_id", serde_json::json!("workspace-a")),
            ("language", serde_json::json!("Japanese")),
        ] {
            let artifact = serde_json::json!({
                "feature": { "subjektiv": { (field): value } }
            });
            let error = resolve_profile_artifact_value(
                artifact,
                ProfileSource::Registry {
                    source: ProfileRegistrySource::Builtin,
                    name: "test".to_string(),
                    path: None,
                    provenance: None,
                },
                tmp.path(),
                "test-worker",
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("unknown field"),
                "unexpected error for {field}: {error}"
            );
        }
    }

    #[test]
    fn ambient_plugin_directories_do_not_affect_builtin_profile_resolution() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("workspace/nested");
        std::fs::create_dir_all(&workspace).unwrap();
        for root in [tmp.path(), tmp.path().join("workspace").as_path()] {
            let package = root.join(".yoi/plugins/broken.yoi-plugin");
            std::fs::create_dir_all(package.parent().unwrap()).unwrap();
            std::fs::write(package, b"malformed ambient package").unwrap();
        }

        let resolved = ProfileResolver::new()
            .with_workspace_base(&workspace)
            .resolve_for_target(
                &ProfileSelector::source_named(ProfileRegistrySource::Builtin, "default"),
                ProfileResolveOptions::with_worker_name("standalone-worker"),
                ProfileExecutionTarget::Standalone,
            )
            .unwrap();

        assert_eq!(resolved.manifest.worker.name, "standalone-worker");
    }

    #[test]
    fn profile_rejects_dynamic_plugin_configuration() {
        let tmp = TempDir::new().unwrap();
        for body in [
            "[feature.plugins]\nenabled = true\n",
            "[[plugins.enabled]]\nid = \"explicit:example\"\n",
        ] {
            let profile = write_profile(tmp.path(), "plugin.toml", body);
            let error = ProfileResolver::new()
                .with_workspace_base(tmp.path())
                .resolve(
                    &ProfileSelector::path(profile),
                    ProfileResolveOptions::with_worker_name("runtime-worker"),
                )
                .unwrap_err();
            assert!(
                error.to_string().contains("unknown field"),
                "unexpected error: {error}"
            );
        }
    }

    #[test]
    fn builtin_standalone_resolves_as_a_local_capability_profile() {
        let tmp = TempDir::new().unwrap();
        let resolved = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve_for_target(
                &ProfileSelector::source_named(ProfileRegistrySource::Builtin, "standalone"),
                ProfileResolveOptions::with_worker_name("standalone-worker"),
                ProfileExecutionTarget::Standalone,
            )
            .unwrap();

        assert!(matches!(
            &resolved.source,
            ProfileSource::Registry {
                source: ProfileRegistrySource::Builtin,
                name,
                path: None,
                provenance: Some(provenance),
                ..
            } if name == "standalone" && provenance.starts_with("profiles/standalone.dcdl#sha256:")
        ));
        assert!(resolved.manifest.feature.task.enabled);
        assert!(resolved.manifest.feature.web.enabled);
        assert!(resolved.manifest.feature.image.enabled);
        assert!(resolved.manifest.feature.sub_worker.enabled);
        assert!(resolved.manifest.scope.allow.iter().any(|rule| {
            rule.permission == protocol::Permission::Write
                && rule.target == tmp.path()
                && rule.symlink_policy == protocol::SymlinkPolicy::Logical
        }));
        assert!(resolved.manifest.delegation_scope.allow.iter().any(|rule| {
            rule.permission == protocol::Permission::Write
                && rule.target == tmp.path()
                && rule.symlink_policy == protocol::SymlinkPolicy::Logical
        }));
        assert!(!resolved.manifest.feature.ticket.enabled);
        assert!(!resolved.manifest.feature.flow.enabled);
        assert!(!resolved.manifest.feature.worker.enabled);
        assert!(!resolved.manifest.feature.manage_workdir.enabled);
    }

    #[test]
    fn workdir_catalog_does_not_require_workspace_authority_or_grant_scope() {
        let tmp = TempDir::new().unwrap();
        for catalog in [None, Some(false), Some(true)] {
            let mut artifact = serde_json::json!({
                "worker": { "mode": "tools" },
                "feature": { "manage_workdir": { "enabled": false } }
            });
            if let Some(enabled) = catalog {
                artifact["feature"]["workdir_catalog"] = serde_json::json!({ "enabled": enabled });
            }
            let resolved = resolve_profile_artifact_value(
                artifact,
                ProfileSource::Archive {
                    archive_id: "catalog-test".into(),
                    source: "test".into(),
                },
                tmp.path(),
                "catalog-worker",
            )
            .unwrap();
            let manifest = resolved.manifest;
            assert_eq!(
                manifest.feature.workdir_catalog.enabled,
                catalog.unwrap_or(true)
            );
            assert!(!manifest.feature.manage_workdir.enabled);
            assert_eq!(manifest.worker.mode, crate::WorkerMode::Tools);
            assert!(manifest.scope.allow.is_empty());
            assert!(manifest.delegation_scope.allow.is_empty());
            validate_profile_execution_target(&manifest, ProfileExecutionTarget::Standalone)
                .unwrap();

            let mut manage_manifest = manifest;
            manage_manifest.feature.manage_workdir.enabled = true;
            let error = validate_profile_execution_target(
                &manage_manifest,
                ProfileExecutionTarget::Standalone,
            )
            .unwrap_err();
            assert!(matches!(
                error,
                ProfileError::UnsupportedExecutionTarget { requirements, .. }
                    if requirements == vec![WorkspaceAuthorityRequirement::ManageWorkdir]
            ));
        }
    }

    #[test]
    fn each_remaining_merge_request_operation_requires_workspace_authority() {
        let tmp = TempDir::new().unwrap();
        for flag in ["query", "show", "open", "review", "worker_set", "comment"] {
            let mut artifact =
                serde_json::json!({"worker":{"mode":"tools"},"feature":{"merge_request":{}}});
            artifact["feature"]["merge_request"][flag] = serde_json::json!(true);
            let resolved = resolve_profile_artifact_value(
                artifact,
                ProfileSource::Archive {
                    archive_id: "mr-test".into(),
                    source: "test".into(),
                },
                tmp.path(),
                "mr-worker",
            )
            .unwrap();
            assert!(
                matches!(
                    validate_profile_execution_target(&resolved.manifest, ProfileExecutionTarget::Standalone),
                    Err(ProfileError::UnsupportedExecutionTarget { requirements, .. })
                        if requirements.contains(&WorkspaceAuthorityRequirement::MergeRequest)
                ),
                "{flag}"
            );
        }
    }

    #[test]
    fn standalone_rejects_profiles_that_require_workspace_authority() {
        let tmp = TempDir::new().unwrap();
        let error = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve_for_target(
                &ProfileSelector::source_named(ProfileRegistrySource::Builtin, "coder"),
                ProfileResolveOptions::with_worker_name("standalone-worker"),
                ProfileExecutionTarget::Standalone,
            )
            .unwrap_err();
        let diagnostic = error.to_string();

        let ProfileError::UnsupportedExecutionTarget {
            target,
            requirements,
        } = error
        else {
            panic!("unexpected error: {error}");
        };
        assert_eq!(target, ProfileExecutionTarget::Standalone);
        assert!(
            !requirements.contains(&WorkspaceAuthorityRequirement::Subjektiv),
            "subject policy alone is no longer Backend authority"
        );
        assert!(requirements.contains(&WorkspaceAuthorityRequirement::MergeRequest));
        assert!(requirements.contains(&WorkspaceAuthorityRequirement::Ticket));
        assert!(!diagnostic.contains(tmp.path().to_string_lossy().as_ref()));
    }

    #[test]
    fn repository_markers_do_not_change_builtin_profile_authority() {
        let tmp = TempDir::new().unwrap();
        let nested = tmp.path().join("repository/nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(tmp.path().join("repository/.yoi")).unwrap();
        std::fs::write(
            tmp.path().join("repository/.yoi/profiles.toml"),
            "default = { source = 'project', name = 'shadow' }\n",
        )
        .unwrap();

        let discovery = ProfileDiscovery::for_cwd(&nested);
        assert_eq!(discovery.user_config, paths::user_profiles_path());
        assert!(discovery.project_config.is_none());
    }

    #[test]
    fn builtin_coder_uses_sub_worker_control_without_worker_control() {
        let tmp = TempDir::new().unwrap();
        let resolved = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &ProfileSelector::source_named(ProfileRegistrySource::Builtin, "coder"),
                ProfileResolveOptions::with_worker_name("coder-worker"),
            )
            .unwrap();

        assert!(resolved.manifest.feature.sub_worker.enabled);
        assert!(!resolved.manifest.feature.worker.enabled);
    }

    #[test]
    fn profiles_reject_removed_permissions_without_discarding_old_denies() {
        let tmp = TempDir::new().unwrap();
        for policy in [
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!({"default_action":"deny"}),
        ] {
            let error = resolve_profile_artifact_value(
                serde_json::json!({"permissions": policy}),
                ProfileSource::Archive {
                    archive_id: "old-profile".into(),
                    source: "test".into(),
                },
                tmp.path(),
                "test-worker",
            )
            .unwrap_err();
            assert!(error.to_string().contains("permissions"), "{error}");
        }
    }

    #[test]
    fn builtin_read_only_profiles_keep_inspection_without_write_supply() {
        let tmp = TempDir::new().unwrap();
        for name in ["reviewer", "backend-job", "subjektiv-memory-consolidation"] {
            let resolved = ProfileResolver::new()
                .with_workspace_base(tmp.path())
                .resolve(
                    &ProfileSelector::source_named(ProfileRegistrySource::Builtin, name),
                    ProfileResolveOptions::with_worker_name("read-worker"),
                )
                .unwrap();
            let manifest = resolved.manifest;
            assert!(manifest.feature.filesystem.enabled, "{name}");
            assert!(!manifest.feature.filesystem_write.enabled, "{name}");
            assert!(
                manifest
                    .scope
                    .allow
                    .iter()
                    .all(|rule| rule.permission == Permission::Read),
                "{name}"
            );
        }
    }

    #[test]
    fn builtin_async_chat_keeps_compaction_and_coordination_without_filesystem_authority() {
        let tmp = TempDir::new().unwrap();
        let resolved = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &ProfileSelector::source_named(ProfileRegistrySource::Builtin, "async-chat"),
                ProfileResolveOptions::with_worker_name("chat-worker"),
            )
            .unwrap();
        let manifest = resolved.manifest;
        let feature = &manifest.feature;
        assert_eq!(manifest.engine.instruction, "role.async_chat");
        let compaction = manifest
            .compaction
            .as_ref()
            .expect("Subject conversations must remain compactable");
        assert!(matches!(compaction.threshold, Some(1..)));
        assert!(matches!(compaction.request_threshold, Some(1..)));
        assert!(compaction.threshold <= compaction.request_threshold);
        let standard = resolve_builtin_profile_artifact("builtin:default")
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved.raw_artifact["compaction"], standard["compaction"],
            "inherit only the shared compaction policy, not base filesystem authority"
        );
        assert!(resolved.raw_artifact["scope"].is_null());
        assert!(resolved.raw_artifact["delegation_scope"].is_null());
        assert!(manifest.scope.allow.is_empty());
        assert!(manifest.delegation_scope.allow.is_empty());
        assert!(manifest.mcp.stdio_servers.is_empty());
        assert!(feature.subjektiv.profile.enabled);
        assert!(feature.subjektiv.profile.chat.enabled);
        assert!(!feature.subjektiv.profile.consolidation_tools);
        assert!(feature.subjektiv.profile.extraction.enabled);
        assert!(feature.subjektiv.workspace_settings.is_none());
        assert!(!feature.subjektiv.execution_enabled());
        assert!(!feature.task.enabled);
        assert!(!feature.sub_worker.enabled);
        assert!(!feature.flow.enabled);
        assert!(feature.worker.enabled);
        assert!(feature.worker.direct_spawn);
        assert!(feature.workspace_worker_discovery.enabled);
        assert!(feature.ticket.enabled);
        assert!(feature.ticket.authoring);
        assert!(feature.ticket.thread);
        assert!(!feature.ticket.intake);
        assert!(feature.ticket.workflow);
        assert!(feature.merge_request.query);
        assert!(feature.merge_request.show);
        assert!(!feature.merge_request.open);
        assert!(!feature.merge_request.review);
        assert!(feature.manage_workdir.enabled);
        assert!(!feature.orchestration.enabled);
        assert_eq!(
            manifest.web.as_ref().and_then(|web| web.enabled),
            Some(false)
        );
        assert!(feature.drive.enabled);
        for flag in [
            feature.web,
            feature.image,
            feature.workdir_catalog,
            feature.workspace_config,
        ] {
            assert!(!flag.enabled);
        }

        assert!(!feature.filesystem.enabled);
        assert!(!feature.filesystem_write.enabled);
        assert!(!feature.bash.enabled);
        assert!(resolved.manifest_snapshot.get("permissions").is_none());
    }

    #[test]
    fn builtin_profiles_do_not_implicitly_enable_subject_chat() {
        for entry in builtin_profile_entrypoints() {
            if entry.selector == Some("builtin:async-chat") {
                continue;
            }
            let artifact = resolve_builtin_profile_artifact(entry.selector.unwrap())
                .unwrap()
                .unwrap();
            let feature: FeatureConfigPartial =
                serde_json::from_value(artifact["feature"].clone()).unwrap();
            assert!(
                !crate::FeatureConfig::from(feature)
                    .subjektiv
                    .profile
                    .chat
                    .enabled,
                "{:?} must remain opted out",
                entry.selector
            );
        }
    }

    #[test]
    fn builtin_companion_combines_runtime_and_sub_worker_control_with_discovery() {
        let tmp = TempDir::new().unwrap();
        let resolved = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &ProfileSelector::source_named(ProfileRegistrySource::Builtin, "companion"),
                ProfileResolveOptions::with_worker_name("companion-worker"),
            )
            .unwrap();

        assert!(resolved.manifest.feature.manage_workdir.enabled);
        assert!(resolved.manifest.feature.sub_worker.enabled);
        assert!(resolved.manifest.feature.worker.enabled);
        assert!(!resolved.manifest.feature.worker.direct_spawn);
        assert!(resolved.manifest.feature.workspace_worker_discovery.enabled);
    }

    #[test]
    fn builtin_orchestrator_enables_reviewer_handoff_and_cleanup_without_self_review() {
        let tmp = TempDir::new().unwrap();
        let resolved = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &ProfileSelector::source_named(ProfileRegistrySource::Builtin, "orchestrator"),
                ProfileResolveOptions::with_worker_name("orchestrator-worker"),
            )
            .unwrap();
        let feature = resolved.manifest.feature;

        assert!(feature.sub_worker.enabled);
        assert!(feature.worker.enabled);
        assert!(feature.worker.direct_spawn);
        assert!(feature.manage_workdir.enabled);
        assert!(feature.merge_request.query);
        assert!(feature.merge_request.show);
        assert!(!feature.merge_request.open);
        assert!(!feature.merge_request.review);
    }

    #[test]
    fn profile_resolution_requires_runtime_worker_name() {
        let tmp = TempDir::new().unwrap();
        let err = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &ProfileSelector::source_named(ProfileRegistrySource::Builtin, "companion"),
                ProfileResolveOptions::default(),
            )
            .unwrap_err();
        assert!(matches!(err, ProfileError::MissingRuntimeWorkerName));
    }

    #[test]
    fn profile_preserves_raw_legacy_input_but_snapshots_only_model_reasoning() {
        let raw = serde_json::json!({
            "model": {"ref": "provider/model"},
            "engine": {"reasoning": -1, "max_tokens": 2048}
        });
        let source = ProfileSource::Path {
            path: "/profiles/example.json".into(),
        };
        let resolved =
            resolve_profile_artifact(source, Path::new("/workspace"), raw.clone()).unwrap();
        assert_eq!(resolved.raw_artifact, raw);
        assert_eq!(resolved.manifest.engine.max_tokens, Some(2048));
        assert_eq!(resolved.manifest_snapshot["model"]["reasoning"], -1);
        let engine = &resolved.manifest_snapshot["engine"];
        assert!(engine.get("reasoning").is_none());
    }

    #[test]
    fn profile_rejects_mixed_reasoning_after_composition() {
        let raw = serde_json::json!({
            "model": {"reasoning": "high"},
            "engine": {"reasoning": 4096}
        });
        let source = ProfileSource::Path {
            path: "/profiles/example.json".into(),
        };
        let error = resolve_profile_artifact(source, Path::new("/workspace"), raw).unwrap_err();
        assert!(error.to_string().contains("model.reasoning"));
        assert!(error.to_string().contains("engine.reasoning"));
    }

    #[test]
    fn resolves_toml_profile_with_runtime_worker_name_and_scope_intent() {
        let tmp = TempDir::new().unwrap();
        let profile = write_profile(
            tmp.path(),
            "coder.toml",
            r#"
slug = "coder"
scope = "workspace_read"
worker = { mode = "wip" }

[model]
scheme = "anthropic"
model_id = "claude-sonnet-4-20250514"
reasoning = "high"
"#,
        );
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let resolved = ProfileResolver::new()
            .with_workspace_base(&workspace)
            .resolve(
                &ProfileSelector::path(&profile),
                ProfileResolveOptions::with_worker_name("runtime-worker"),
            )
            .unwrap();
        assert_eq!(resolved.manifest.worker.name, "runtime-worker");
        assert_eq!(resolved.manifest.worker.mode, crate::WorkerMode::Wip);
        assert_eq!(resolved.manifest.model.scheme, Some(SchemeKind::Anthropic));
        assert_eq!(
            resolved.manifest.model.reasoning,
            Some(ReasoningControl::Effort(ReasoningEffort::High))
        );
        assert_eq!(resolved.manifest.scope.allow[0].target, workspace);
        assert!(resolved.manifest.delegation_scope.allow.is_empty());
        assert_eq!(
            resolved.manifest.scope.allow[0].permission,
            Permission::Read
        );
        assert_eq!(
            resolved.profile.as_ref().unwrap().name.as_deref(),
            Some("coder")
        );
    }

    #[test]
    fn profile_artifact_resolves_named_mcp_stdio_config_without_starting_command() {
        let tmp = TempDir::new().unwrap();
        let profile = write_profile(
            tmp.path(),
            "mcp.json",
            r#"{
  "slug": "mcp",
  "model": { "scheme": "anthropic", "model_id": "claude-sonnet-4-20250514" },
  "mcp": {
    "stdio_server": [
      {
        "name": "filesystem",
        "command": "definitely-not-spawned-during-profile-resolution",
        "args": ["--root", "."],
        "cwd": { "kind": "path", "path": "servers" },
        "env": {
          "inherit": ["PATH"],
          "set": {
            "SAFE_MODE": { "kind": "literal", "value": "1" },
            "API_TOKEN": { "kind": "secret_ref", "ref": "providers/mcp-token" },
            "FROM_ENV": { "kind": "env_ref", "name": "MCP_TOKEN" }
          }
        }
      }
    ]
  }
}"#,
        );
        std::fs::create_dir(tmp.path().join("servers")).unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();

        let resolved = ProfileResolver::new()
            .with_workspace_base(&workspace)
            .resolve(
                &ProfileSelector::path(&profile),
                ProfileResolveOptions::with_worker_name("runtime-worker"),
            )
            .unwrap();

        let server = &resolved.manifest.mcp.stdio_servers[0];
        assert_eq!(server.name, "filesystem");
        assert_eq!(
            server.command,
            "definitely-not-spawned-during-profile-resolution"
        );
        assert!(matches!(
            server.cwd,
            Some(McpStdioCwdPolicy::Path { ref path }) if path == &tmp.path().join("servers")
        ));
        assert!(matches!(
            server.env.set["API_TOKEN"],
            crate::McpEnvValue::SecretRef { .. }
        ));
    }

    #[test]
    fn resolves_profile_feature_flags_without_runtime_state() {
        let tmp = TempDir::new().unwrap();
        let profile = write_profile(
            tmp.path(),
            "feature.toml",
            r#"
slug = "feature"
scope = "workspace_read"
delegation_scope = "workspace_write"

[model]
scheme = "anthropic"
model_id = "claude-sonnet-4-20250514"

[feature.task]
enabled = true

[feature.web]
enabled = true

[feature.sub_worker]
enabled = true

[feature.ticket]
enabled = true
authoring = false
thread = false
intake = false

[feature.merge_request]
show = true
open = false
review = true

[feature.orchestration]
enabled = false
"#,
        );
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let resolved = ProfileResolver::new()
            .with_workspace_base(&workspace)
            .resolve(
                &ProfileSelector::path(&profile),
                ProfileResolveOptions::with_worker_name("runtime-worker"),
            )
            .unwrap();
        assert_eq!(resolved.manifest.worker.name, "runtime-worker");
        assert!(resolved.manifest.feature.task.enabled);
        assert!(resolved.manifest.feature.web.enabled);
        assert!(resolved.manifest.feature.sub_worker.enabled);
        assert!(resolved.manifest.feature.ticket.enabled);
        assert!(!resolved.manifest.feature.ticket.authoring);
        assert!(!resolved.manifest.feature.ticket.thread);
        assert!(!resolved.manifest.feature.ticket.intake);
        assert_eq!(
            resolved.manifest.feature.merge_request,
            crate::MergeRequestFeatureConfig {
                show: true,
                review: true,
                ..Default::default()
            }
        );
        assert!(!resolved.manifest.feature.orchestration.enabled);
        assert_eq!(
            resolved.manifest.delegation_scope.allow[0].target,
            workspace
        );
    }

    #[test]
    fn compact_tokens_uses_explicit_context_limits() {
        let tmp = TempDir::new().unwrap();
        let profile = write_profile(
            tmp.path(),
            "ratio.toml",
            r#"
[model]
ref = "codex-oauth/gpt-5.5"

[compaction]
kind = "tokens"
threshold = 136000
request_threshold = 204000
worker_context_max_tokens = 68000
"#,
        );
        let resolved = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &ProfileSelector::path(profile),
                ProfileResolveOptions::with_worker_name("p"),
            )
            .unwrap();
        let c = resolved.manifest.compaction.unwrap();
        assert_eq!(c.threshold, Some(136000));
        assert_eq!(c.request_threshold, Some(204000));
        assert_eq!(c.worker_context_max_tokens, 68000);
    }

    #[test]
    fn rejects_manifest_shaped_runtime_and_authority_fields() {
        for (value, needle) in [
            (serde_json::json!({"manifest": {}}), "manifest"),
            (serde_json::json!({"config": {}}), "config"),
            (serde_json::json!({"worker": {"name": "bad"}}), "worker"),
            (
                serde_json::json!({"model": {"ref": "codex-oauth/gpt-5.5"}, "scope": {"allow": []}}),
                "scope.allow",
            ),
            (
                serde_json::json!({"model": {"ref": "codex-oauth/gpt-5.5"}, "scope": {"deny": []}}),
                "scope.deny",
            ),
        ] {
            let err = resolve_profile_artifact(
                ProfileSource::Path {
                    path: PathBuf::from("/profiles/bad.json"),
                },
                Path::new("/workspace"),
                value,
            )
            .unwrap_err();
            assert!(err.to_string().contains(needle), "unexpected error: {err}");
        }
    }
    #[test]
    fn rejects_absolute_profile_paths() {
        let err = resolve_profile_artifact(ProfileSource::Path { path: PathBuf::from("/profiles/bad.json") }, Path::new("/workspace"), serde_json::json!({"model": { "scheme": "anthropic", "model_id": "m", "auth": {"kind":"api_key", "file":"/secret/key"} }, "scope": "workspace_write"})).unwrap_err();
        assert!(err.to_string().contains("model.auth.file"));
    }
    #[test]
    fn unsupported_profile_extension_has_clear_diagnostic() {
        let tmp = TempDir::new().unwrap();
        let path = write_profile(tmp.path(), "legacy.txt", "{}");
        let err = ProfileResolver::new()
            .with_workspace_base(tmp.path())
            .resolve(
                &ProfileSelector::path(path),
                ProfileResolveOptions::default(),
            )
            .unwrap_err();
        assert!(matches!(err, ProfileError::UnsupportedProfileType { .. }));
        assert!(
            err.to_string()
                .contains("Profiles must be .json or .toml artifacts")
        );
    }
    #[test]
    fn explicit_discovery_sources_preserve_non_workspace_tooling_contract() {
        let tmp = TempDir::new().unwrap();
        let user_config = tmp.path().join("profiles.toml");
        let project_dir = tmp.path().join("project/.yoi");
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_config = project_dir.join("profiles.toml");
        std::fs::write(
            &user_config,
            "default = \"coder\"\n[profile]\ncoder = \"profiles/user-coder.toml\"\n",
        )
        .unwrap();
        std::fs::write(&project_config, "default = \"project:coder\"\n[profile.coder]\npath = \"profiles/project-coder.toml\"\ndescription = \"Project coder\"\n").unwrap();
        let registry = ProfileDiscovery::with_sources(Some(user_config), Some(project_config))
            .discover()
            .unwrap();
        let default = registry.default_entry().unwrap();
        assert_eq!(default.source, ProfileRegistrySource::Project);
        assert_eq!(default.name, "coder");
        assert!(
            default
                .path
                .as_ref()
                .unwrap()
                .ends_with("profiles/project-coder.toml")
        );
    }
    #[test]
    fn default_marks_direct_profile_entry() {
        let tmp = TempDir::new().unwrap();
        let project_dir = tmp.path().join("project/.yoi");
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_config = project_dir.join("profiles.toml");
        std::fs::write(
            &project_config,
            "default = \"coder\"\n[profile]\ncoder = \"profiles/coder.toml\"\n",
        )
        .unwrap();
        let registry = ProfileDiscovery::with_sources(None, Some(project_config))
            .discover()
            .unwrap();
        let default = registry.default_entry().unwrap();
        assert_eq!(default.source, ProfileRegistrySource::Project);
        assert_eq!(default.name, "coder");
        assert!(default.is_default);
        assert_eq!(
            registry
                .entries()
                .iter()
                .filter(|entry| entry.is_default)
                .count(),
            1
        );
    }
    #[test]
    fn unqualified_ambiguous_names_fail_closed() {
        let mut registry = ProfileRegistry::default();
        registry.push_entry(ProfileRegistryEntry::path(
            ProfileRegistrySource::User,
            "coder".to_string(),
            PathBuf::from("/user/coder.toml"),
            None,
        ));
        registry.push_entry(ProfileRegistryEntry::path(
            ProfileRegistrySource::Project,
            "coder".to_string(),
            PathBuf::from("/project/coder.toml"),
            None,
        ));
        let err = registry
            .select(&ProfileSelector::named("coder"))
            .unwrap_err();
        assert!(matches!(err, ProfileError::AmbiguousProfileName { .. }));
        let selected = registry
            .select(&ProfileSelector::source_named(
                ProfileRegistrySource::Project,
                "coder",
            ))
            .unwrap();
        assert_eq!(
            selected.path.as_deref(),
            Some(Path::new("/project/coder.toml"))
        );
    }
}
