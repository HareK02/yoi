use std::collections::{BTreeMap, BTreeSet};

use server_api::TicketEventDetail;
use worker_runtime::identity::RuntimeWorkerRef;

use crate::{Result, store::ControlPlaneStore};

fn worker_identity(identity: &str) -> Option<RuntimeWorkerRef> {
    let (runtime, worker) = identity.strip_prefix("worker:")?.split_once('/')?;
    if runtime.is_empty() || worker.is_empty() || worker.contains('/') {
        return None;
    }
    Some(RuntimeWorkerRef::new(runtime, worker))
}

/// Only projected posts participate; author and editor remain audit identities.
pub(crate) fn worker_identities<'a>(
    posts: impl IntoIterator<Item = &'a TicketEventDetail>,
) -> BTreeSet<RuntimeWorkerRef> {
    posts
        .into_iter()
        .flat_map(|post| [post.author.as_deref(), post.edited_by.as_deref()])
        .flatten()
        .filter_map(worker_identity)
        .collect()
}

pub(crate) fn apply_worker_keys<'a>(
    posts: impl IntoIterator<Item = &'a mut TicketEventDetail>,
    keys: &BTreeMap<RuntimeWorkerRef, String>,
) {
    let key = |identity: Option<&str>| {
        identity
            .and_then(worker_identity)
            .and_then(|worker| keys.get(&worker).cloned())
    };
    for post in posts {
        post.author_worker_key = key(post.author.as_deref());
        post.edited_by_worker_key = key(post.edited_by.as_deref());
    }
}

/// Enrich only the returned posts in one bounded lookup. A retained key
/// makes no claim about registry presence, readability or control authority.
pub(crate) fn project_worker_keys<'a>(
    store: &dyn ControlPlaneStore,
    workspace_id: &str,
    posts: impl IntoIterator<Item = &'a mut TicketEventDetail>,
) -> Result<()> {
    let posts = posts.into_iter().collect::<Vec<_>>();
    let workers = worker_identities(posts.iter().map(|post| &**post));
    let keys = store.worker_resource_keys(workspace_id, &workers)?;
    apply_worker_keys(posts, &keys);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_worker_audit_identities_are_lookup_candidates() {
        for identity in [
            "01a20e6d-0ec3-7ef3-933c-ccc80d10f03a",
            "W-1000",
            "workspace-user:[\"worker:runtime/id\",\"user\"]",
            "worker:runtime",
            "worker:/id",
            "worker:runtime/",
            "worker:runtime/id/extra",
        ] {
            assert!(worker_identity(identity).is_none(), "{identity}");
        }
        assert_eq!(
            worker_identity("worker:runtime/id"),
            Some(RuntimeWorkerRef::new("runtime", "id"))
        );
    }
}
