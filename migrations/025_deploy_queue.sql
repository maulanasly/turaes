-- Local deploys are queued rows carried out by one process (see reconcile.rs).
ALTER TABLE deployments ADD COLUMN action TEXT NOT NULL DEFAULT 'deploy';
ALTER TABLE deployments ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
-- 1 when a deploy failed on the app's own settings rather than in turaes.
ALTER TABLE deployments ADD COLUMN refused INTEGER NOT NULL DEFAULT 0;
-- The slot a deploy replaced (`a`, `b` or `legacy`) and when to stop it.
ALTER TABLE applications ADD COLUMN drain_slot TEXT;
ALTER TABLE applications ADD COLUMN drain_at TEXT;
CREATE INDEX idx_deployments_queued ON deployments(application_id) WHERE status = 'queued';

-- Deploys cut off before there was a queue must not start now. They get their
-- own start as the end, so that old ones raise no alert.
UPDATE deployments
   SET status = 'failed', finished_at = started_at,
       log = coalesce(log, 'interrupted by a restart of turaes')
 WHERE status IN ('queued', 'installing')
   AND application_id IN (SELECT id FROM applications WHERE server_id = 'local');
