-- Persistent cache for enriched lyrics (synced/plain hits and negative TTL).
CREATE TABLE library_enriched_lyrics (
  lookup_key TEXT PRIMARY KEY,
  status TEXT NOT NULL CHECK(status IN ('found', 'missing')),
  synced INTEGER NOT NULL DEFAULT 0,
  source TEXT,
  language TEXT,
  payload_json TEXT,
  updated_at_ms INTEGER NOT NULL,
  expires_at_ms INTEGER
) STRICT;
CREATE INDEX library_enriched_lyrics_expires
  ON library_enriched_lyrics(status, expires_at_ms);
