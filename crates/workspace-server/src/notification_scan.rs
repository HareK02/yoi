use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::time::Duration;

use crate::Result;

// Recovery scans update durable offer order, so they still need a writer
// transaction. Waiting for another writer here holds the catalog connection
// mutex and blocks unrelated binding reads. A failed reservation offers nothing:
// the existing durable recovery trigger retries later, without changing cursors,
// acknowledgements, or fairness. This is not admission for a user mutation.
//
// Call only while owning the connection mutex and storage lifecycle lease. Limit
// the nonwaiting policy to BEGIN: restore the connection's original timeout before
// any domain SQL or commit, including when reservation fails. Do not apply this to
// authority reservations, JTI consumption, or notification capture/send/ack.
pub(super) fn begin(conn: &Connection) -> Result<Transaction<'_>> {
    let timeout_ms: u64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
    conn.busy_timeout(Duration::ZERO)?;
    let reserved = Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
    conn.busy_timeout(Duration::from_millis(timeout_ms))?;
    Ok(reserved?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_restores_timeout_before_sql_and_after_nested_transaction_error() {
        let connection = Connection::open_in_memory().unwrap();
        connection.busy_timeout(Duration::from_millis(137)).unwrap();
        connection
            .execute_batch("CREATE TABLE effects(value INTEGER)")
            .unwrap();
        {
            let tx = begin(&connection).unwrap();
            assert_eq!(
                tx.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, u64>(0))
                    .unwrap(),
                137
            );
            tx.execute("INSERT INTO effects VALUES (1)", []).unwrap();
            assert!(begin(&connection).is_err());
            assert_eq!(
                connection
                    .query_row("PRAGMA busy_timeout", [], |r| r.get::<_, u64>(0))
                    .unwrap(),
                137
            );
            // Nested admission failure must not undo the caller's transaction.
            tx.commit().unwrap();
        }
        {
            let tx = begin(&connection).unwrap();
            tx.execute("INSERT INTO effects VALUES (2)", []).unwrap();
            // Ordinary transaction rollback still owns failed scan effects.
        }
        assert_eq!(
            connection
                .query_row("SELECT sum(value) FROM effects", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
