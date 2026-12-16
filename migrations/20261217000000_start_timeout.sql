-- How long an app may take until it answers its first request
ALTER TABLE deployments ADD COLUMN start_timeout_secs INTEGER NOT NULL DEFAULT 15;
