-- Artifacts confirmed uploaded to object storage (R2). `location` names the
-- endpoint, bucket and prefix, so pointing turaes at another bucket never
-- makes it believe the new one already holds the files.
CREATE TABLE IF NOT EXISTS remote_artifacts (
    location    TEXT NOT NULL,
    hash        TEXT NOT NULL,
    size_bytes  INTEGER NOT NULL,
    uploaded_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (location, hash)
);
