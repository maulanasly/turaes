-- Backups an app's agent makes of its SQLite database. `report` is what the
-- agent said last, replaced as a whole.
CREATE TABLE IF NOT EXISTS backup_plans (
    application_id  TEXT PRIMARY KEY REFERENCES applications(id) ON DELETE CASCADE,
    -- Path inside the app's directory; empty means the only database there.
    database        TEXT NOT NULL DEFAULT '',
    -- JSON list of cron lines; empty means only on request and before deploys.
    schedules       TEXT NOT NULL DEFAULT '[]',
    time_zone       TEXT NOT NULL,
    keep_hours      INTEGER NOT NULL,
    keep_days       INTEGER NOT NULL,
    offsite         INTEGER NOT NULL,
    offsite_days    INTEGER NOT NULL,
    offsite_months  INTEGER NOT NULL,
    -- age public key for the R2 copies; empty means not encrypted by turaes.
    recipient       TEXT NOT NULL DEFAULT '',
    before_deploy   INTEGER NOT NULL,
    late_minutes    INTEGER NOT NULL,
    -- Goes up once per "Back up now". Starts at 1: the first copy is made
    -- right away.
    attempt         INTEGER NOT NULL DEFAULT 1,
    updated_at      INTEGER NOT NULL,
    report          TEXT,
    reported_at     TEXT
);
