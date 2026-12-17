-- The hosted tenant is the Lab project (SCR-97), not the team: a job and a
-- lab event belong to a project. Standalone rows keep their NULL tenant.
ALTER TABLE jobs RENAME COLUMN account_id TO project_id;
DROP INDEX jobs_account_idx;
CREATE INDEX jobs_project_idx ON jobs (project_id);
ALTER TABLE lab_events RENAME COLUMN account_id TO project_id;
-- An event queued before this release names a team where the contract now
-- wants a project, and its payload no longer parses: drop them (drain the
-- outbox before upgrading, see the release's deploy notes).
DELETE FROM lab_events;
