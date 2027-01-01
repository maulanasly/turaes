-- Stop, start, restart and remove of local apps, asked for here and carried
-- out by the reconciler. A later request replaces one still waiting.
ALTER TABLE applications ADD COLUMN action TEXT;
-- Goes up with each new request, so that an older one can tell it was replaced.
ALTER TABLE applications ADD COLUMN action_seq INTEGER NOT NULL DEFAULT 0;
-- Newest deployment when it was asked for: the two run in the order asked.
ALTER TABLE applications ADD COLUMN action_after INTEGER NOT NULL DEFAULT 0;
-- Why the last action failed.
ALTER TABLE applications ADD COLUMN action_error TEXT;
