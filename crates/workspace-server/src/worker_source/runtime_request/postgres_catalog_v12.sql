-- Preserve the legacy global AUTOINCREMENT record even if no grant with that
-- ID survives. This is optional evidence, not a live allocator or a grant.
CREATE TABLE legacy_drive_grant_allocator (
    singleton BOOL PRIMARY KEY CHECK (singleton),
    sqlite_high_watermark BIGINT NOT NULL
        CHECK (sqlite_high_watermark >= 0 AND sqlite_high_watermark < 9223372036854775807)
);
