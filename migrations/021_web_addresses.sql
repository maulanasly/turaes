-- Apps whose agent sets up nginx and a certificate for their domains. A row
-- means "managed"; an app without one keeps its domain as a note.
CREATE TABLE IF NOT EXISTS web_addresses (
    application_id  TEXT PRIMARY KEY REFERENCES applications(id) ON DELETE CASCADE,
    max_body_mb     INTEGER NOT NULL DEFAULT 10,
    -- Goes up once per "Try again".
    attempt         INTEGER NOT NULL DEFAULT 0,
    -- As last reported by the agent.
    state           TEXT NOT NULL DEFAULT 'waiting',
    message         TEXT NOT NULL DEFAULT '',
    cert_expires_at TEXT,
    config          TEXT,
    checked_at      TEXT,
    created_at      TEXT NOT NULL DEFAULT (datetime('now'))
);
