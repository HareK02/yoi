//! Path authority and delegation scope checks.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use arc_swap::{ArcSwap, Guard};

use crate::{Permission, ScopeConfig, ScopeRule, SymlinkPolicy};

/// Checks Worker path authority and authority delegable to children.
///
/// Rule targets must already be absolute paths resolved by
/// [`crate::WorkerManifestConfig::resolve_paths`]. Each rule retains a lexically
/// normalized logical identity and a symlink-resolved identity. Allows default to
/// `resolved`; explicit `logical` rules allow logical paths even when link targets
/// lie outside the logical subtree. Denies check both identities, preventing aliases
/// or symlinks from bypassing restrictions.
///
/// [`Scope`] grants direct access; [`DelegationScope`] grants authority transferable
/// to children. Direct access alone does not permit delegation. Delegated rules must
/// fit existing allows, including permission, recursion, and symlink policy, and
/// must not overlap denies. A `resolved` allow cannot expand into a `logical` rule.
///
/// Parent write restrictions during delegation can be additional denies. On return,
/// remove added rules one at a time by exact match, without lifting preexisting
/// denies in the same region. [`SharedScope`] serializes mutations and exposes the
/// same latest scope to checks. File-operation path validation and reclaiming
/// authority when children stop remain with their respective owners.
#[derive(Debug, Clone)]
pub struct Scope {
    allow: Vec<ResolvedRule>,
    deny: Vec<ResolvedRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedRule {
    /// Absolute, lexically normalized target as presented through the Workdir.
    logical_target: PathBuf,
    /// Absolute target after provider-side symbolic-link resolution.
    resolved_target: PathBuf,
    permission: Permission,
    recursive: bool,
    symlink_policy: SymlinkPolicy,
}

/// Parsed filesystem authority this Worker may pass to spawned children.
///
/// Unlike [`Scope`], an empty allow list is valid and means no delegation
/// authority. Direct tools never consult this type.
#[derive(Debug, Clone)]
pub struct DelegationScope {
    allow: Vec<ResolvedRule>,
    deny: Vec<ResolvedRule>,
}

impl DelegationScope {
    pub fn from_config(config: &ScopeConfig) -> Result<Self, ScopeError> {
        let allow = config
            .allow
            .iter()
            .map(resolve_rule)
            .collect::<Result<Vec<_>, _>>()?;
        let deny = config
            .deny
            .iter()
            .map(resolve_rule)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { allow, deny })
    }

    pub fn is_empty(&self) -> bool {
        self.allow.is_empty()
    }

    pub fn allows_rule(&self, requested: &ScopeRule) -> Result<bool, ScopeError> {
        let requested = resolve_rule(requested)?;
        let covered = self
            .allow
            .iter()
            .any(|candidate| rule_covers(candidate, &requested));
        if !covered {
            return Ok(false);
        }
        let denied = self
            .deny
            .iter()
            .any(|deny| denial_overlaps_requested(deny, &requested));
        Ok(!denied)
    }
}

fn permission_covers(available: Permission, requested: Permission) -> bool {
    match (available, requested) {
        (Permission::Write, Permission::Write)
        | (Permission::Write, Permission::Read)
        | (Permission::Read, Permission::Read) => true,
        (Permission::Read, Permission::Write) => false,
    }
}

fn permission_denies_requested(denied: Permission, requested: Permission) -> bool {
    match (denied, requested) {
        (Permission::Write, Permission::Write)
        | (Permission::Read, Permission::Read)
        | (Permission::Read, Permission::Write) => true,
        (Permission::Write, Permission::Read) => false,
    }
}

fn rule_covers(available: &ResolvedRule, requested: &ResolvedRule) -> bool {
    permission_covers(available.permission, requested.permission)
        && available.symlink_policy >= requested.symlink_policy
        && rule_path_set_contains(
            available,
            requested,
            match available.symlink_policy {
                SymlinkPolicy::Resolved => RuleIdentity::Resolved,
                SymlinkPolicy::Logical => RuleIdentity::Logical,
            },
        )
}

fn denial_overlaps_requested(deny: &ResolvedRule, requested: &ResolvedRule) -> bool {
    permission_denies_requested(deny.permission, requested.permission)
        && (rule_path_sets_overlap(deny, requested, RuleIdentity::Logical)
            || rule_path_sets_overlap(deny, requested, RuleIdentity::Resolved))
}

#[derive(Clone, Copy)]
enum RuleIdentity {
    Logical,
    Resolved,
}

fn rule_target(rule: &ResolvedRule, identity: RuleIdentity) -> &Path {
    match identity {
        RuleIdentity::Logical => &rule.logical_target,
        RuleIdentity::Resolved => &rule.resolved_target,
    }
}

fn rule_path_set_contains(
    available: &ResolvedRule,
    requested: &ResolvedRule,
    identity: RuleIdentity,
) -> bool {
    let available_target = rule_target(available, identity);
    let requested_target = rule_target(requested, identity);
    match (available.recursive, requested.recursive) {
        // A recursive grant contains every possible requested path below its target.
        (true, _) => requested_target.starts_with(available_target),
        // A non-recursive grant contains only the target and its direct children;
        // a recursive request always includes descendants beyond that finite-depth
        // set.
        (false, true) => false,
        // Two non-recursive rules have the same finite-depth set only when their
        // target is identical. A request rooted at a direct child would also grant
        // that child's children, which are grandchildren of `available.target`.
        (false, false) => requested_target == available_target,
    }
}

fn rule_path_sets_overlap(
    left: &ResolvedRule,
    right: &ResolvedRule,
    identity: RuleIdentity,
) -> bool {
    let left_target = rule_target(left, identity);
    let right_target = rule_target(right, identity);
    match (left.recursive, right.recursive) {
        (true, true) => {
            left_target.starts_with(right_target) || right_target.starts_with(left_target)
        }
        (true, false) => recursive_and_non_recursive_sets_overlap(left_target, right_target),
        (false, true) => recursive_and_non_recursive_sets_overlap(right_target, left_target),
        (false, false) => {
            left_target == right_target
                || direct_child(left_target, right_target)
                || direct_child(right_target, left_target)
        }
    }
}

fn recursive_and_non_recursive_sets_overlap(
    recursive_target: &Path,
    non_recursive_target: &Path,
) -> bool {
    // The non-recursive set is `{target} + direct children`. It overlaps a
    // recursive subtree when either the non-recursive target is inside that
    // subtree, or the recursive subtree begins at the non-recursive target or
    // one of its direct children.
    non_recursive_target.starts_with(recursive_target)
        || recursive_target == non_recursive_target
        || direct_child(recursive_target, non_recursive_target)
}

fn direct_child(child: &Path, parent: &Path) -> bool {
    child.parent().is_some_and(|candidate| candidate == parent)
}

/// Errors raised when constructing a [`Scope`] from a [`ScopeConfig`].
#[derive(Debug, thiserror::Error)]
pub enum ScopeError {
    #[error("scope must declare at least one [[scope.allow]] rule")]
    EmptyAllow,
    #[error("scope target must be absolute: {}", .0.display())]
    RelativeTarget(PathBuf),
    #[error("failed to resolve scope target {}: {source}", .path.display())]
    ResolveTarget {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl Scope {
    pub fn empty() -> Self {
        Self {
            allow: Vec::new(),
            deny: Vec::new(),
        }
    }

    /// Build a [`Scope`] from a declarative [`ScopeConfig`].
    ///
    /// Every `target` in `config` must already be absolute — per-layer
    /// resolution happens upstream in
    /// [`crate::WorkerManifestConfig::resolve_paths`] so that cascade merge
    /// operates on fully-qualified paths. A lingering relative target
    /// here signals an upstream bug and is rejected.
    pub fn from_config(config: &ScopeConfig) -> Result<Self, ScopeError> {
        if config.allow.is_empty() {
            return Err(ScopeError::EmptyAllow);
        }
        let allow = config
            .allow
            .iter()
            .map(resolve_rule)
            .collect::<Result<Vec<_>, _>>()?;
        let deny = config
            .deny
            .iter()
            .map(resolve_rule)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { allow, deny })
    }

    /// Convenience constructor for tests and simple setups: a single
    /// recursive `allow(Write)` rule rooted at `root` with the default
    /// resolved-target symlink policy.
    pub fn writable(root: impl AsRef<Path>) -> std::io::Result<Self> {
        let root = normalize_path(root.as_ref()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "scope root must be an absolute path without root traversal",
            )
        })?;
        let resolved_root = resolve_path(&root)?;
        Ok(Self {
            allow: vec![ResolvedRule {
                logical_target: root,
                resolved_target: resolved_root,
                permission: Permission::Write,
                recursive: true,
                symlink_policy: SymlinkPolicy::Resolved,
            }],
            deny: Vec::new(),
        })
    }

    /// Return one rule target in the identity selected by its symlink policy.
    pub fn resolved_target(rule: &ScopeRule) -> Result<PathBuf, ScopeError> {
        let rule = resolve_rule(rule)?;
        Ok(match rule.symlink_policy {
            SymlinkPolicy::Resolved => rule.resolved_target,
            SymlinkPolicy::Logical => rule.logical_target,
        })
    }

    /// Return whether this effective scope fully contains a requested rule.
    /// This is used when attenuating provider authority without mutating the
    /// parent scope.
    pub fn allows_rule(&self, requested: &ScopeRule) -> Result<bool, ScopeError> {
        let requested = resolve_rule(requested)?;
        let covered = self
            .allow
            .iter()
            .any(|candidate| rule_covers(candidate, &requested));
        if !covered {
            return Ok(false);
        }
        let denied = self
            .deny
            .iter()
            .any(|deny| denial_overlaps_requested(deny, &requested));
        Ok(!denied)
    }

    /// Effective permission for `path`.
    ///
    /// Returns `None` when `path` is outside every allow rule, or when
    /// deny rules have knocked it below `Read`.
    pub fn permission_at(&self, path: &Path) -> Option<Permission> {
        let logical = normalize_path(path)?;
        let resolved = resolve_path(&logical).ok()?;
        self.permission_at_paths(&logical, &resolved)
    }

    /// Effective permission for a path whose logical and provider-resolved
    /// identities were obtained inside the filesystem provider boundary.
    pub fn permission_at_paths(&self, logical: &Path, resolved: &Path) -> Option<Permission> {
        let logical = normalize_path(logical)?;
        let resolved = normalize_path(resolved)?;
        let mut effective: Option<Permission> = None;
        for rule in &self.allow {
            let candidate = match rule.symlink_policy {
                SymlinkPolicy::Resolved => &resolved,
                SymlinkPolicy::Logical => &logical,
            };
            if rule.matches(candidate, rule.symlink_policy) {
                effective = match effective {
                    None => Some(rule.permission),
                    Some(cur) => Some(cur.max(rule.permission)),
                };
            }
        }
        let mut effective = effective?;

        // Deny rules always inspect both identities. This prevents a logical
        // alias or a second symlink to the same target from bypassing a deny.
        let mut min_deny: Option<Permission> = None;
        for rule in &self.deny {
            if rule.matches(&logical, SymlinkPolicy::Logical)
                || rule.matches(&resolved, SymlinkPolicy::Resolved)
            {
                min_deny = match min_deny {
                    None => Some(rule.permission),
                    Some(cur) => Some(cur.min(rule.permission)),
                };
            }
        }
        if let Some(cap) = min_deny {
            match cap {
                Permission::Read => return None,
                Permission::Write => effective = effective.min(Permission::Read),
            }
        }
        Some(effective)
    }

    /// Conservative traversal predicate, not permission to read any entry.
    /// A sparse grant can start below a directory that isn't itself readable.
    pub fn may_read_below(&self, logical: &Path, resolved: &Path) -> bool {
        let (Some(logical), Some(resolved)) = (normalize_path(logical), normalize_path(resolved))
        else {
            return false;
        };
        if self.deny.iter().any(|rule| {
            rule.recursive
                && rule.permission == Permission::Read
                && (logical.starts_with(&rule.logical_target)
                    || resolved.starts_with(&rule.resolved_target))
        }) {
            return false;
        }
        self.allow.iter().any(|rule| {
            let (dir, target) = match rule.symlink_policy {
                SymlinkPolicy::Logical => (&logical, &rule.logical_target),
                SymlinkPolicy::Resolved => (&resolved, &rule.resolved_target),
            };
            let Ok(suffix) = target.strip_prefix(dir) else {
                // Recursive denies covering this directory were checked above.
                return rule.recursive && dir.starts_with(target);
            };
            // The overlap starts below this directory. A deny may cover
            // that whole grant even though it doesn't cover this ancestor.
            // Project the same suffix in both identities of the no-follow walk.
            let logical_start = logical.join(suffix);
            let resolved_start = resolved.join(suffix);
            !self.deny.iter().any(|deny| {
                deny.permission == Permission::Read
                    && if deny.recursive {
                        logical_start.starts_with(&deny.logical_target)
                            || resolved_start.starts_with(&deny.resolved_target)
                    } else {
                        !rule.recursive
                            && (logical_start == deny.logical_target
                                || resolved_start == deny.resolved_target)
                    }
            })
        })
    }

    /// Shorthand: `permission_at(path) >= Some(Read)`.
    pub fn is_readable(&self, path: &Path) -> bool {
        matches!(
            self.permission_at(path),
            Some(Permission::Read | Permission::Write)
        )
    }

    /// Shorthand: `permission_at(path) == Some(Write)`.
    pub fn is_writable(&self, path: &Path) -> bool {
        matches!(self.permission_at(path), Some(Permission::Write))
    }

    /// Iterate over absolute paths granted at least `Read` by an allow
    /// rule, preserving declaration order. Does not account for deny
    /// rules, which only cap effective permission at query time.
    pub fn readable_paths(&self) -> impl Iterator<Item = &Path> {
        self.allow.iter().map(|r| r.logical_target.as_path())
    }

    /// Allow rules with their targets resolved to absolute paths.
    ///
    /// Used by the worker-allocation, where every Worker's allocation
    /// must be expressed in absolute terms so prefix comparisons are
    /// meaningful across processes.
    pub fn allow_rules(&self) -> Vec<ScopeRule> {
        self.allow
            .iter()
            .map(|r| ScopeRule {
                target: r.logical_target.clone(),
                permission: r.permission,
                recursive: r.recursive,
                symlink_policy: r.symlink_policy,
            })
            .collect()
    }

    /// Deny rules with their targets resolved to absolute paths.
    ///
    /// Counterpart to [`allow_rules`](Self::allow_rules); together they
    /// round-trip through [`ScopeConfig`] for callers that need to
    /// rebuild a scope after layering extra rules on top of an
    /// already-constructed [`Scope`].
    pub fn deny_rules(&self) -> Vec<ScopeRule> {
        self.deny
            .iter()
            .map(|r| ScopeRule {
                target: r.logical_target.clone(),
                permission: r.permission,
                recursive: r.recursive,
                symlink_policy: r.symlink_policy,
            })
            .collect()
    }

    /// Iterate over absolute paths granted `Write` by an allow rule.
    /// Subset of [`readable_paths`](Self::readable_paths).
    pub fn writable_paths(&self) -> impl Iterator<Item = &Path> {
        self.allow
            .iter()
            .filter(|r| r.permission == Permission::Write)
            .map(|r| r.logical_target.as_path())
    }

    /// Build a new [`Scope`] equal to `self` with `extra_allow` appended
    /// to the allow set. Used by dynamic-scope grow paths
    /// (e.g. controller adding the bash-output Read rule, future
    /// external `GrantScope`).
    pub fn with_added_allow_rules(
        &self,
        extra_allow: impl IntoIterator<Item = ScopeRule>,
    ) -> Result<Self, ScopeError> {
        let mut config = ScopeConfig {
            allow: self.allow_rules(),
            deny: self.deny_rules(),
        };
        config.allow.extend(extra_allow);
        Self::from_config(&config)
    }

    /// Build a new [`Scope`] equal to `self` with `extra_deny` appended
    /// to the deny set. Used by dynamic-scope shrink paths
    /// (e.g. SubWorkerSpawn-style delegation that strips Write from the
    /// spawner without touching its allow rules).
    pub fn with_added_deny_rules(
        &self,
        extra_deny: impl IntoIterator<Item = ScopeRule>,
    ) -> Result<Self, ScopeError> {
        let mut config = ScopeConfig {
            allow: self.allow_rules(),
            deny: self.deny_rules(),
        };
        config.deny.extend(extra_deny);
        Self::from_config(&config)
    }

    /// Build a new [`Scope`] with one matching deny rule removed for each
    /// rule in `remove_deny`.
    ///
    /// This is intentionally exact (after the same target resolution used
    /// by [`Scope::from_config`]) rather than geometric: reclaiming a
    /// delegated child must remove the deny layer that was added for that
    /// child without broadening any explicit base deny that merely overlaps
    /// the delegated path. Missing rules are ignored, making repeated
    /// reclaim calls harmless.
    pub fn with_removed_deny_rules(
        &self,
        remove_deny: impl IntoIterator<Item = ScopeRule>,
    ) -> Result<Self, ScopeError> {
        let mut deny = self.deny.clone();
        for rule in remove_deny {
            let resolved = resolve_rule(&rule)?;
            if let Some(idx) = deny.iter().position(|existing| existing == &resolved) {
                deny.remove(idx);
            }
        }
        Ok(Self {
            allow: self.allow.clone(),
            deny,
        })
    }

    /// Human-readable grouping of allow rules, suitable for embedding in
    /// LLM system prompts. Deny rules are intentionally omitted — they
    /// only cap effective permission and surface them would mislead the
    /// reader about what paths are accessible. Rules with
    /// `recursive = false` are tagged with a trailing `[non-recursive]`
    /// marker so the model does not assume child paths are included.
    ///
    /// ```text
    /// Readable:
    ///   - /abs/path1 [non-recursive]
    /// Writable:
    ///   - /abs/path2
    /// ```
    pub fn summary(&self) -> String {
        fn push_rule(out: &mut String, rule: &ResolvedRule) {
            out.push_str("  - ");
            out.push_str(&rule.logical_target.display().to_string());
            if rule.symlink_policy == SymlinkPolicy::Logical {
                out.push_str(" [logical-symlinks]");
            }
            if !rule.recursive {
                out.push_str(" [non-recursive]");
            }
            out.push('\n');
        }

        let mut out = String::new();
        if !self.allow.is_empty() {
            out.push_str("Readable:\n");
            for rule in &self.allow {
                push_rule(&mut out, rule);
            }
        }
        let writable: Vec<&ResolvedRule> = self
            .allow
            .iter()
            .filter(|r| r.permission == Permission::Write)
            .collect();
        if !writable.is_empty() {
            out.push_str("Writable:\n");
            for rule in &writable {
                push_rule(&mut out, rule);
            }
        }
        if out.ends_with('\n') {
            out.pop();
        }
        out
    }
}

/// Shared, atomically-swappable view of a [`Scope`].
///
/// Built around [`ArcSwap`] so the hot path (permission checks inside a local
/// WorkdirSession provider) reads the current scope lock-free. Mutators are
/// serialised by an internal `Mutex` so concurrent `update` calls do
/// not lose each other's contributions.
///
/// All clones share the same underlying state — a `SharedScope` cloned
/// out to multiple consumers (Worker, local WorkdirSession providers, future
/// grant/revoke callers) sees every update.
#[derive(Debug, Clone)]
pub struct SharedScope {
    inner: Arc<SharedScopeInner>,
}

#[derive(Debug)]
struct SharedScopeInner {
    scope: ArcSwap<Scope>,
    /// Serialises read-modify-write update transactions so a producer
    /// can read the current scope, build a derived one, and store it
    /// without losing concurrent updates.
    write_lock: Mutex<()>,
}

impl SharedScope {
    /// Wrap an owned [`Scope`] in a shared, atomically-swappable handle.
    pub fn new(scope: Scope) -> Self {
        Self {
            inner: Arc::new(SharedScopeInner {
                scope: ArcSwap::from_pointee(scope),
                write_lock: Mutex::new(()),
            }),
        }
    }

    /// Snapshot the current scope. Cheap and lock-free; the returned
    /// guard borrows the live scope for as long as it is held.
    pub fn load(&self) -> Guard<Arc<Scope>> {
        self.inner.scope.load()
    }

    /// Snapshot the current scope into an owned `Arc<Scope>`. Useful
    /// when the caller needs a value that outlives the load guard
    /// (e.g. cloning into another struct).
    pub fn snapshot(&self) -> Arc<Scope> {
        self.inner.scope.load_full()
    }

    /// Read-modify-write transaction. `f` is called with the current
    /// scope and returns a derived one (or an error). The internal
    /// write lock ensures that two concurrent `update` calls see each
    /// other's results — the second observes the first's output as its
    /// input.
    pub fn update<F>(&self, f: F) -> Result<(), ScopeError>
    where
        F: FnOnce(&Scope) -> Result<Scope, ScopeError>,
    {
        let _guard = self.inner.write_lock.lock().expect("scope mutex poisoned");
        let current = self.inner.scope.load();
        let new = f(&current)?;
        self.inner.scope.store(Arc::new(new));
        Ok(())
    }
}

impl ResolvedRule {
    fn matches(&self, path: &Path, identity: SymlinkPolicy) -> bool {
        let target = match identity {
            SymlinkPolicy::Resolved => &self.resolved_target,
            SymlinkPolicy::Logical => &self.logical_target,
        };
        if self.recursive {
            path.starts_with(target)
        } else {
            path == target || path.parent() == Some(target.as_path())
        }
    }
}

fn resolve_rule(rule: &ScopeRule) -> Result<ResolvedRule, ScopeError> {
    if !rule.target.is_absolute() {
        return Err(ScopeError::RelativeTarget(rule.target.clone()));
    }
    let logical_target = normalize_path(&rule.target).ok_or_else(|| ScopeError::ResolveTarget {
        path: rule.target.clone(),
        source: std::io::Error::new(std::io::ErrorKind::Other, "could not absolutize target"),
    })?;
    let resolved_target =
        resolve_path(&logical_target).map_err(|source| ScopeError::ResolveTarget {
            path: rule.target.clone(),
            source,
        })?;
    Ok(ResolvedRule {
        logical_target,
        resolved_target,
        permission: rule.permission,
        recursive: rule.recursive,
        symlink_policy: rule.symlink_policy,
    })
}

/// Resolve every existing path component while retaining a missing final tail.
/// A dangling symlink is rejected rather than treated as an ordinary missing
/// component because its resolved authority cannot be established.
fn resolve_path(path: &Path) -> std::io::Result<PathBuf> {
    let mut cursor = path;
    let mut missing = Vec::<OsString>::new();
    loop {
        match std::fs::canonicalize(cursor) {
            Ok(mut resolved) => {
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return normalize_path(&resolved).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "resolved target is not an absolute normalized path",
                    )
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(cursor)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
                {
                    return Err(error);
                }
                let name = cursor.file_name().ok_or(error)?;
                missing.push(name.to_os_string());
                cursor = cursor.parent().ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "scope target has no existing ancestor",
                    )
                })?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Normalize an absolute path for lexical scope comparison without consulting
/// filesystem metadata or resolving symbolic links.
fn normalize_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized.is_absolute().then_some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn rule(target: &Path, permission: Permission, recursive: bool) -> ScopeRule {
        ScopeRule {
            target: target.to_path_buf(),
            permission,
            recursive,
            symlink_policy: Default::default(),
        }
    }

    fn allow_rule(target: &Path, permission: Permission) -> ScopeRule {
        rule(target, permission, true)
    }

    #[test]
    fn writable_shortcut_permits_root() {
        let dir = TempDir::new().unwrap();
        let scope = Scope::writable(dir.path()).unwrap();
        assert!(scope.is_writable(&dir.path().join("a.txt")));
        assert!(scope.is_readable(&dir.path().join("a.txt")));
    }

    #[test]
    fn writable_shortcut_rejects_outside() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let scope = Scope::writable(dir.path()).unwrap();
        assert!(!scope.is_readable(&outside.path().join("x")));
    }

    #[test]
    fn allow_write_grants_read_and_write() {
        let dir = TempDir::new().unwrap();
        let cfg = ScopeConfig {
            allow: vec![allow_rule(dir.path(), Permission::Write)],
            deny: Vec::new(),
        };
        let scope = Scope::from_config(&cfg).unwrap();
        let f = dir.path().join("a.txt");
        assert_eq!(scope.permission_at(&f), Some(Permission::Write));
    }

    #[test]
    fn allow_read_only() {
        let dir = TempDir::new().unwrap();
        let cfg = ScopeConfig {
            allow: vec![allow_rule(dir.path(), Permission::Read)],
            deny: Vec::new(),
        };
        let scope = Scope::from_config(&cfg).unwrap();
        let f = dir.path().join("a.txt");
        assert_eq!(scope.permission_at(&f), Some(Permission::Read));
        assert!(scope.is_readable(&f));
        assert!(!scope.is_writable(&f));
    }

    #[test]
    fn deny_write_downgrades_to_read() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let cfg = ScopeConfig {
            allow: vec![allow_rule(dir.path(), Permission::Write)],
            deny: vec![allow_rule(&sub, Permission::Write)],
        };
        let scope = Scope::from_config(&cfg).unwrap();
        let f = sub.join("a.txt");
        assert_eq!(scope.permission_at(&f), Some(Permission::Read));
        // outside the deny, still writable.
        assert_eq!(
            scope.permission_at(&dir.path().join("top.txt")),
            Some(Permission::Write)
        );
    }

    #[test]
    fn deny_read_removes_access_entirely() {
        let dir = TempDir::new().unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"").unwrap();
        let cfg = ScopeConfig {
            allow: vec![allow_rule(dir.path(), Permission::Write)],
            deny: vec![allow_rule(&secret, Permission::Read)],
        };
        let scope = Scope::from_config(&cfg).unwrap();
        assert_eq!(scope.permission_at(&secret), None);
    }

    #[test]
    fn multiple_allow_rules_take_max() {
        let dir = TempDir::new().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        let cfg = ScopeConfig {
            allow: vec![
                allow_rule(dir.path(), Permission::Read),
                allow_rule(&docs, Permission::Write),
            ],
            deny: Vec::new(),
        };
        let scope = Scope::from_config(&cfg).unwrap();
        assert_eq!(
            scope.permission_at(&dir.path().join("a.txt")),
            Some(Permission::Read)
        );
        assert_eq!(
            scope.permission_at(&docs.join("a.txt")),
            Some(Permission::Write)
        );
    }

    #[test]
    fn non_recursive_rule_matches_direct_children_only() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        let cfg = ScopeConfig {
            allow: vec![ScopeRule {
                target: dir.path().to_path_buf(),
                permission: Permission::Write,
                recursive: false,
                symlink_policy: Default::default(),
            }],
            deny: Vec::new(),
        };
        let scope = Scope::from_config(&cfg).unwrap();
        assert!(scope.is_writable(&dir.path().join("top.txt")));
        assert!(!scope.is_writable(&nested.join("deep.txt")));
    }

    #[test]
    fn delegation_non_recursive_grant_rejects_child_non_recursive_request() {
        let dir = TempDir::new().unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let delegation = DelegationScope::from_config(&ScopeConfig {
            allow: vec![rule(dir.path(), Permission::Write, false)],
            deny: Vec::new(),
        })
        .unwrap();

        assert!(
            !delegation
                .allows_rule(&rule(&child, Permission::Write, false))
                .unwrap(),
            "a non-recursive child request includes grandchildren outside the parent non-recursive grant"
        );
    }

    #[test]
    fn delegation_non_recursive_grant_allows_exact_non_recursive_request() {
        let dir = TempDir::new().unwrap();
        let delegation = DelegationScope::from_config(&ScopeConfig {
            allow: vec![rule(dir.path(), Permission::Write, false)],
            deny: Vec::new(),
        })
        .unwrap();

        assert!(
            delegation
                .allows_rule(&rule(dir.path(), Permission::Write, false))
                .unwrap(),
            "identical non-recursive path sets should be delegable"
        );
    }

    #[test]
    fn delegation_recursive_grant_allows_child_non_recursive_request() {
        let dir = TempDir::new().unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let delegation = DelegationScope::from_config(&ScopeConfig {
            allow: vec![rule(dir.path(), Permission::Write, true)],
            deny: Vec::new(),
        })
        .unwrap();

        assert!(
            delegation
                .allows_rule(&rule(&child, Permission::Write, false))
                .unwrap(),
            "recursive parent grants cover non-recursive child path sets"
        );
    }

    #[test]
    fn delegation_non_recursive_deny_overlaps_child_recursive_request() {
        let dir = TempDir::new().unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let delegation = DelegationScope::from_config(&ScopeConfig {
            allow: vec![rule(dir.path(), Permission::Write, true)],
            deny: vec![rule(dir.path(), Permission::Write, false)],
        })
        .unwrap();

        assert!(
            !delegation
                .allows_rule(&rule(&child, Permission::Write, true))
                .unwrap(),
            "non-recursive deny at the parent includes the direct child path requested recursively"
        );
    }

    #[test]
    fn empty_allow_rejected() {
        let cfg = ScopeConfig {
            allow: Vec::new(),
            deny: Vec::new(),
        };
        let err = Scope::from_config(&cfg).unwrap_err();
        assert!(matches!(err, ScopeError::EmptyAllow));
    }

    #[test]
    fn relative_target_rejected_as_invariant_violation() {
        let cfg = ScopeConfig {
            allow: vec![ScopeRule {
                target: PathBuf::from("relative/path"),
                permission: Permission::Read,
                recursive: true,
                symlink_policy: Default::default(),
            }],
            deny: Vec::new(),
        };
        let err = Scope::from_config(&cfg).unwrap_err();
        assert!(matches!(err, ScopeError::RelativeTarget(_)));
    }

    #[test]
    fn rejects_traversal_attack() {
        let dir = TempDir::new().unwrap();
        let scope = Scope::writable(dir.path()).unwrap();
        let traversal = dir.path().join("../../../etc/passwd");
        assert!(!scope.is_readable(&traversal));
    }

    #[cfg(unix)]
    #[test]
    fn scope_defaults_to_resolved_symlink_authority_and_logical_is_explicit() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("outside.txt"), "visible through link").unwrap();
        symlink(outside.path(), dir.path().join("external")).unwrap();

        let resolved = Scope::writable(dir.path()).unwrap();
        assert!(!resolved.is_readable(&dir.path().join("external/outside.txt")));
        assert!(!resolved.is_writable(&dir.path().join("external/new.txt")));

        let logical = Scope::from_config(&ScopeConfig {
            allow: vec![ScopeRule {
                target: dir.path().to_path_buf(),
                permission: Permission::Write,
                recursive: true,
                symlink_policy: SymlinkPolicy::Logical,
            }],
            deny: Vec::new(),
        })
        .unwrap();
        assert!(logical.is_readable(&dir.path().join("external/outside.txt")));
        assert!(logical.is_writable(&dir.path().join("external/new.txt")));
        assert!(!logical.is_readable(&outside.path().join("outside.txt")));
        assert!(!logical.is_writable(&outside.path().join("new.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn deny_rules_match_both_logical_alias_and_resolved_target() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        let secret = root.path().join("secret");
        std::fs::create_dir(&secret).unwrap();
        std::fs::write(secret.join("key"), "hidden").unwrap();
        symlink(&secret, root.path().join("alias")).unwrap();
        let scope = Scope::from_config(&ScopeConfig {
            allow: vec![ScopeRule {
                target: root.path().to_path_buf(),
                permission: Permission::Write,
                recursive: true,
                symlink_policy: SymlinkPolicy::Logical,
            }],
            deny: vec![ScopeRule {
                target: secret,
                permission: Permission::Read,
                recursive: true,
                symlink_policy: SymlinkPolicy::Logical,
            }],
        })
        .unwrap();

        assert!(!scope.is_readable(&root.path().join("alias/key")));
    }

    #[test]
    fn delegation_symlink_policy_is_monotonically_attenuated() {
        let root = TempDir::new().unwrap();
        let mut parent_rule = allow_rule(root.path(), Permission::Write);
        parent_rule.symlink_policy = SymlinkPolicy::Logical;
        let logical_parent = DelegationScope::from_config(&ScopeConfig {
            allow: vec![parent_rule],
            deny: Vec::new(),
        })
        .unwrap();
        let resolved_child = allow_rule(&root.path().join("child"), Permission::Read);
        assert!(logical_parent.allows_rule(&resolved_child).unwrap());

        let resolved_parent = DelegationScope::from_config(&ScopeConfig {
            allow: vec![allow_rule(root.path(), Permission::Write)],
            deny: Vec::new(),
        })
        .unwrap();
        let mut logical_child = resolved_child;
        logical_child.symlink_policy = SymlinkPolicy::Logical;
        assert!(!resolved_parent.allows_rule(&logical_child).unwrap());
    }

    #[test]
    fn summary_lists_readable_and_writable() {
        let dir = TempDir::new().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        let cfg = ScopeConfig {
            allow: vec![
                allow_rule(dir.path(), Permission::Read),
                allow_rule(&docs, Permission::Write),
            ],
            deny: Vec::new(),
        };
        let scope = Scope::from_config(&cfg).unwrap();
        let summary = scope.summary();
        assert!(summary.contains("Readable:"));
        assert!(summary.contains("Writable:"));
        assert!(summary.contains(&dir.path().canonicalize().unwrap().display().to_string()));
        assert!(summary.contains(&docs.canonicalize().unwrap().display().to_string()));
        assert!(!summary.ends_with('\n'));
    }

    #[test]
    fn summary_excludes_deny_rules() {
        let dir = TempDir::new().unwrap();
        let secret = dir.path().join("secret");
        std::fs::create_dir(&secret).unwrap();
        let cfg = ScopeConfig {
            allow: vec![allow_rule(dir.path(), Permission::Write)],
            deny: vec![allow_rule(&secret, Permission::Read)],
        };
        let scope = Scope::from_config(&cfg).unwrap();
        let summary = scope.summary();
        assert!(!summary.contains("secret"));
    }

    #[test]
    fn summary_marks_non_recursive_rules() {
        let dir = TempDir::new().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        let cfg = ScopeConfig {
            allow: vec![
                ScopeRule {
                    target: docs.clone(),
                    permission: Permission::Read,
                    recursive: false,
                    symlink_policy: Default::default(),
                },
                ScopeRule {
                    target: dir.path().to_path_buf(),
                    permission: Permission::Write,
                    recursive: true,
                    symlink_policy: Default::default(),
                },
            ],
            deny: Vec::new(),
        };
        let scope = Scope::from_config(&cfg).unwrap();
        let summary = scope.summary();
        let docs_canon = docs.canonicalize().unwrap().display().to_string();
        let dir_canon = dir.path().canonicalize().unwrap().display().to_string();
        assert!(
            summary.contains(&format!("{docs_canon} [non-recursive]")),
            "expected non-recursive marker in: {summary}"
        );
        // Recursive rule must NOT carry the marker.
        assert!(
            !summary.contains(&format!("{dir_canon} [non-recursive]")),
            "recursive rule incorrectly marked: {summary}"
        );
    }

    #[test]
    fn readable_paths_includes_writable() {
        let dir = TempDir::new().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        let cfg = ScopeConfig {
            allow: vec![
                allow_rule(dir.path(), Permission::Read),
                allow_rule(&docs, Permission::Write),
            ],
            deny: Vec::new(),
        };
        let scope = Scope::from_config(&cfg).unwrap();
        let readable: Vec<_> = scope.readable_paths().collect();
        let writable: Vec<_> = scope.writable_paths().collect();
        assert_eq!(readable.len(), 2);
        assert_eq!(writable.len(), 1);
        assert!(writable.iter().all(|w| readable.contains(w)));
    }

    #[test]
    fn resolves_new_nested_file_inside_scope() {
        let dir = TempDir::new().unwrap();
        let scope = Scope::writable(dir.path()).unwrap();
        let deep = dir.path().join("a/b/c/new.txt");
        assert!(scope.is_writable(&deep));
    }

    #[test]
    fn with_added_allow_rules_grows_readable_set() {
        let dir = TempDir::new().unwrap();
        let extra = TempDir::new().unwrap();
        let base = Scope::writable(dir.path()).unwrap();
        assert!(!base.is_readable(&extra.path().join("x")));
        let extended = base
            .with_added_allow_rules([ScopeRule {
                target: extra.path().to_path_buf(),
                permission: Permission::Read,
                recursive: true,
                symlink_policy: Default::default(),
            }])
            .unwrap();
        assert!(extended.is_readable(&extra.path().join("x")));
        assert!(extended.is_writable(&dir.path().join("y")));
    }

    #[test]
    fn with_added_deny_rules_demotes_write_to_read() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let base = Scope::writable(dir.path()).unwrap();
        let demoted = base
            .with_added_deny_rules([ScopeRule {
                target: sub.clone(),
                permission: Permission::Write,
                recursive: true,
                symlink_policy: Default::default(),
            }])
            .unwrap();
        let f = sub.join("a.txt");
        assert_eq!(demoted.permission_at(&f), Some(Permission::Read));
        assert_eq!(
            demoted.permission_at(&dir.path().join("top.txt")),
            Some(Permission::Write)
        );
    }

    #[test]
    fn with_removed_deny_rules_reclaims_one_matching_layer() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let rule = ScopeRule {
            target: sub.clone(),
            permission: Permission::Write,
            recursive: true,
            symlink_policy: Default::default(),
        };
        let base = Scope::writable(dir.path())
            .unwrap()
            .with_added_deny_rules([rule.clone(), rule.clone()])
            .unwrap();

        let reclaimed_once = base.with_removed_deny_rules([rule.clone()]).unwrap();
        assert_eq!(
            reclaimed_once.permission_at(&sub.join("a.txt")),
            Some(Permission::Read),
            "one duplicate deny layer must remain"
        );

        let reclaimed_twice = reclaimed_once
            .with_removed_deny_rules([rule.clone()])
            .unwrap();
        assert_eq!(
            reclaimed_twice.permission_at(&sub.join("a.txt")),
            Some(Permission::Write)
        );

        let reclaimed_again = reclaimed_twice.with_removed_deny_rules([rule]).unwrap();
        assert_eq!(
            reclaimed_again.permission_at(&sub.join("a.txt")),
            Some(Permission::Write),
            "missing rules are ignored for idempotent reclaim"
        );
    }

    #[test]
    fn shared_scope_load_returns_current_value() {
        let dir = TempDir::new().unwrap();
        let shared = SharedScope::new(Scope::writable(dir.path()).unwrap());
        assert!(shared.load().is_writable(&dir.path().join("a.txt")));
    }

    #[test]
    fn shared_scope_update_replaces_view_atomically() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let shared = SharedScope::new(Scope::writable(dir.path()).unwrap());
        let target = sub.join("a.txt");
        assert_eq!(
            shared.load().permission_at(&target),
            Some(Permission::Write)
        );
        shared
            .update(|cur| {
                cur.with_added_deny_rules([ScopeRule {
                    target: sub.clone(),
                    permission: Permission::Write,
                    recursive: true,
                    symlink_policy: Default::default(),
                }])
            })
            .unwrap();
        assert_eq!(shared.load().permission_at(&target), Some(Permission::Read));
    }

    #[test]
    fn shared_scope_clones_share_state() {
        let dir = TempDir::new().unwrap();
        let extra = TempDir::new().unwrap();
        let a = SharedScope::new(Scope::writable(dir.path()).unwrap());
        let b = a.clone();
        assert!(!b.load().is_readable(&extra.path().join("x")));
        a.update(|cur| {
            cur.with_added_allow_rules([ScopeRule {
                target: extra.path().to_path_buf(),
                permission: Permission::Read,
                recursive: true,
                symlink_policy: Default::default(),
            }])
        })
        .unwrap();
        assert!(b.load().is_readable(&extra.path().join("x")));
    }

    #[test]
    fn directory_scan_prunes_denied_and_shallow_branches_but_keeps_sparse_ancestors() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let rule = |name: &str, recursive| ScopeRule {
            target: root.join(name),
            recursive,
            permission: Permission::Read,
            symlink_policy: SymlinkPolicy::Resolved,
        };
        let scope = Scope::from_config(&ScopeConfig {
            allow: vec![rule("", false), rule("parent/deep", true)],
            deny: vec![rule("parent/deep/private", true)],
        })
        .unwrap();
        for (logical, resolved, expected) in [
            ("parent", "parent", true),
            ("other", "other", false),
            ("alias", "parent/deep", true),
            ("alias", "parent/deep/private", false),
            ("parent/deep/private", "parent/deep", false),
        ] {
            assert_eq!(
                scope.may_read_below(&root.join(logical), &root.join(resolved)),
                expected
            );
        }
    }
}
