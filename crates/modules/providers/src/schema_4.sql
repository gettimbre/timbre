CREATE TABLE providers_plugin_meta (
    provider TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL,
    display_name TEXT NOT NULL,
    plugin_version TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
) STRICT;
