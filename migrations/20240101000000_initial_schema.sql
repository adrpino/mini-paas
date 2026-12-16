-- Initial schema for Mini-PaaS

CREATE TABLE IF NOT EXISTS users (
    id UUID PRIMARY KEY,
    email TEXT UNIQUE NOT NULL,
    password_hash TEXT NOT NULL,
    is_admin BOOLEAN DEFAULT FALSE,
    created_at TIMESTAMPTZ DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS api_keys (
    id UUID PRIMARY KEY,
    user_id UUID REFERENCES users(id) ON DELETE CASCADE,
    key_hash TEXT UNIQUE NOT NULL,
    name TEXT NOT NULL,
    created_at TIMESTAMPTZ DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS deployments (
    id TEXT PRIMARY KEY,
    user_id UUID REFERENCES users(id) ON DELETE CASCADE,
    subdomain TEXT UNIQUE NOT NULL,
    image_name TEXT NOT NULL,
    status TEXT NOT NULL, -- 'RUNNING' or 'SLEEPING'
    container_id TEXT,
    address TEXT, -- 'ip:port' the proxy forwards to while RUNNING
    memory_limit_mb INTEGER DEFAULT 128,
    scale_to_zero BOOLEAN DEFAULT TRUE,
    last_accessed_at TIMESTAMPTZ DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS environment_variables (
    id UUID PRIMARY KEY,
    deployment_id TEXT REFERENCES deployments(id) ON DELETE CASCADE,
    key_name TEXT NOT NULL,
    encrypted_value BYTEA NOT NULL,
    nonce BYTEA NOT NULL
);

-- Indices for performance
CREATE INDEX IF NOT EXISTS idx_api_keys_hash ON api_keys(key_hash);
CREATE INDEX IF NOT EXISTS idx_deployments_subdomain ON deployments(subdomain);


-- Dashboard sessions, in the layout tower-sessions-sqlx-store's PostgresStore expects
CREATE SCHEMA IF NOT EXISTS "tower_sessions";

CREATE TABLE IF NOT EXISTS "tower_sessions"."session" (
    id TEXT PRIMARY KEY NOT NULL,
    data BYTEA NOT NULL,
    expiry_date TIMESTAMPTZ NOT NULL
);
