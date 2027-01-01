-- The app runs with the stricter systemd sandbox.
ALTER TABLE applications ADD COLUMN strict INTEGER NOT NULL DEFAULT 0;
