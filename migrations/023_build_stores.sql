-- Admin keys of build stores: with one, the control plane may say which
-- repository uploads an app. Kept apart from the read tokens in
-- build_sources, which every followed app carries.
CREATE TABLE IF NOT EXISTS build_stores (
    url             TEXT PRIMARY KEY,
    admin_token_enc TEXT NOT NULL,
    created_at      TEXT NOT NULL DEFAULT (datetime('now'))
);
