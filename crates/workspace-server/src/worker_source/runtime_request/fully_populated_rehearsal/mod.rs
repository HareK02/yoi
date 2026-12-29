//! Extra source rows and an independent inventory for the combined rehearsal.

mod application;
mod authority;
mod history;
mod storage;

use rusqlite::{Connection, OpenFlags};
use std::{collections::BTreeMap, path::Path};

// Source preflight knows this optional SQLite owner ledger, but PG import does
// not map it and rejects *every* populated instance (see the paired negative
// control in the combined rehearsal). This is not an exemption for new gaps.
pub(super) const STORAGE_ORIGINS: &str = "__yoi_storage_origins";

pub(super) fn seed(db: &Connection) {
    storage::seed(db);
    authority::seed(db);
    history::seed(db);
    application::seed(db);
}

pub(super) struct Coverage(BTreeMap<String, u64>);

impl Coverage {
    pub(super) fn read(archive: &Path) -> Self {
        let db = Connection::open_with_flags(archive, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        db.execute_batch("PRAGMA query_only=ON; BEGIN;").unwrap();
        let mut schema = db
            .prepare("SELECT name FROM main.sqlite_schema WHERE type='table' ORDER BY name")
            .unwrap();
        let names = schema.query_map([], |row| row.get::<_, String>(0)).unwrap();
        Self(
            names
                .map(|name| {
                    let name = name.unwrap();
                    let table = name.replace('"', "\"\"");
                    let rows = db
                        .query_row(&format!("SELECT count(*) FROM main.\"{table}\""), [], |r| {
                            r.get(0)
                        })
                        .unwrap_or_else(|e| panic!("counting SQLite table {name}: {e}"));
                    (name, rows)
                })
                .collect(),
        )
    }

    pub(super) fn unresolved(&self) -> Vec<&str> {
        let blocked = self.0.get(STORAGE_ORIGINS).map(|&rows| {
            assert_eq!(rows, 0, "owner origins are not admissible in the PG import");
            STORAGE_ORIGINS
        });
        let unresolved: Vec<_> = self
            .0
            .iter()
            .filter(|(name, rows)| **rows == 0 && Some(name.as_str()) != blocked)
            .map(|(name, _)| name.as_str())
            .collect();
        let nonempty = self.0.values().filter(|&&rows| rows > 0).count();
        let tables = self.0.len();
        let rows: u64 = self.0.values().sum();
        let status = if nonempty == tables {
            "all tables in this archive nonempty"
        } else {
            "not all source tables nonempty"
        };
        eprintln!(
            "SQLite v157 coverage: {nonempty}/{tables} tables nonempty ({rows} rows); {status}; incompatible present={blocked:?}; unresolved={unresolved:?}"
        );
        eprintln!("SQLite v157 schema-derived row counts: {:?}", self.0);
        unresolved
    }
}

pub(super) fn storage_origins_probe(archive: &Path) -> std::path::PathBuf {
    let probe = archive.with_file_name("incompatible-owner-origins.db");
    std::fs::copy(archive, &probe).unwrap();
    let db = Connection::open(&probe).unwrap();
    // The same layout as the FeatureStorage relocation ledger. Neither the
    // positive archive nor any native store receives this synthetic history.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS __yoi_storage_origins (
            scope TEXT NOT NULL, feature TEXT NOT NULL, physical TEXT NOT NULL,
            request TEXT NOT NULL, PRIMARY KEY(physical,request));
         INSERT INTO __yoi_storage_origins VALUES
            ('fixture-scope','fixture-feature','fixture-file','fixture-request');",
    )
    .unwrap();
    probe
}

pub(super) fn seed_job_reference_migration(db: &Connection) {
    db.execute_batch(
        "INSERT INTO backend_job_reference_migration_targets VALUES
        ('workspace','prior-physical-id'),('also-rehearsal',NULL);
        INSERT INTO backend_job_reference_migration_jobs VALUES
        ('workspace','retired-job-id'),('also-rehearsal','another-retired-job-id');",
    )
    .unwrap();
}
