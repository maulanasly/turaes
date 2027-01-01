-- The default-org bootstrap membership is granted once per user, not whenever
-- a user has no memberships: otherwise removing someone from their last org
-- re-adds them to `default` as viewer on their very next request.
ALTER TABLE users ADD COLUMN bootstrapped_at TEXT;

-- Anyone who has already signed in went through the old bootstrap. Invited
-- users who never signed in (last_seen_at NULL) still get it at first sign-in;
-- it is a no-op for them when the invite already gave them a membership.
UPDATE users SET bootstrapped_at = COALESCE(last_seen_at, created_at)
WHERE last_seen_at IS NOT NULL;
