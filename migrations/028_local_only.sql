-- The app may only talk to programs on its own server.
ALTER TABLE applications ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0;
