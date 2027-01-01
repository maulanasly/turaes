-- Apps that deploy themselves from a build store (`turaes builds`).
CREATE TABLE IF NOT EXISTS build_sources (
    application_id TEXT PRIMARY KEY REFERENCES applications(id) ON DELETE CASCADE,
    url            TEXT NOT NULL,
    token_enc      TEXT NOT NULL,
    -- Newest build already handled, whether or not it worked.
    last_number    INTEGER NOT NULL DEFAULT 0,
    last_result    TEXT,
    checked_at     TEXT,
    created_at     TEXT NOT NULL DEFAULT (datetime('now'))
);
