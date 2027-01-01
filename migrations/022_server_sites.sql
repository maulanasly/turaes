-- The nginx sites a node has, as its agent last reported them. Replaced as a
-- whole, so one JSON list per server is enough.
CREATE TABLE IF NOT EXISTS server_sites (
    server_id   TEXT PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
    sites       TEXT NOT NULL DEFAULT '[]',
    -- Why nginx does not accept its configuration; empty when it does.
    error       TEXT NOT NULL DEFAULT '',
    checked_at  TEXT NOT NULL DEFAULT (datetime('now'))
);
