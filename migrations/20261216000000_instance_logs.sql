-- Output of each app's most recently stopped instance, so a crash can still be looked into
CREATE TABLE instance_logs (
    deployment_id TEXT PRIMARY KEY REFERENCES deployments(id) ON DELETE CASCADE,
    content TEXT NOT NULL,
    stopped_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
);
