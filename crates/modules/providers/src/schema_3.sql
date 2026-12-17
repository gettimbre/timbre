CREATE TABLE providers_resolver_cache (
    user TEXT NOT NULL,
    track_wire TEXT NOT NULL,
    config_hash TEXT NOT NULL,
    target_kind TEXT NOT NULL,
    target_id TEXT NOT NULL,
    match_method TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY (user, track_wire)
) STRICT;

CREATE INDEX providers_resolver_cache_expires_idx
    ON providers_resolver_cache (expires_at_ms ASC);
