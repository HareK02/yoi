//! Transaction boundaries shared by PostgreSQL Workdir writers.

use tokio_postgres::Transaction;

use super::unavailable;
use crate::Result;

/// An absent registration must serialize with reservation and removal too.
/// Acquire Worker authority first, then Workdir keys in sorted order when an
/// operation affects more than one identity. Do not hold this lock over Runtime I/O.
pub(super) async fn lock_workdir(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<()> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(
            jsonb_build_array('yoi-workdir'::text, $1::text, $2::text)::text, 0))",
        &[&workspace, &workdir],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}
