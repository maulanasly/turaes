-- What a worker's agent should make of an app. `restart_seq` goes up once per
-- requested restart, so an agent can tell a new request from one it has done.
ALTER TABLE applications ADD COLUMN desired_state TEXT NOT NULL DEFAULT 'running';
ALTER TABLE applications ADD COLUMN restart_seq INTEGER NOT NULL DEFAULT 0;
