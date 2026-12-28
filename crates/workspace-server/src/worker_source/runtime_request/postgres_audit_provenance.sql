-- Earlier PostgreSQL catalogs never imported this table. Keep their native
-- ownership evidence intact, but never infer it from an SQLite audit payload.
ALTER TABLE audit_events ADD COLUMN sqlite_imported BOOLEAN NOT NULL DEFAULT FALSE;
