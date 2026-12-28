-- Opaque TicketMeta::raw only, independent of canonical Ticket fields. Keep
-- its JSON serialized as text: JSONB cannot represent escaped U+0000 in keys
-- or values, which the SQLite Ticket domain supports.
ALTER TABLE yoi_catalog.typed_tickets ADD COLUMN meta_raw_json TEXT NOT NULL DEFAULT '{}'
    CONSTRAINT typed_ticket_meta_raw_object CHECK (json_typeof(meta_raw_json::json) = 'object');
