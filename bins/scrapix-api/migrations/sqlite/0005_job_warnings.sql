-- The job's warnings (config fields it could not honor, notices raised while
-- it ran), so that they survive a restart.
ALTER TABLE jobs ADD COLUMN warnings TEXT NOT NULL DEFAULT '[]';
