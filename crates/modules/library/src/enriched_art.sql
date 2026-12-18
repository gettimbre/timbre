-- Lookup-key cache for cover art enrichment (positive hits and negative TTL).
CREATE TABLE library_art_lookup_cache (
  lookup_key TEXT PRIMARY KEY,
  status TEXT NOT NULL CHECK(status IN ('found', 'missing')),
  art_hash TEXT REFERENCES library_art ON DELETE SET NULL,
  provider TEXT,
  source_url TEXT,
  updated_at_ms INTEGER NOT NULL,
  expires_at_ms INTEGER
) STRICT;
CREATE INDEX library_art_lookup_cache_expires
  ON library_art_lookup_cache(status, expires_at_ms);

-- Verified enriched originals stored under <data_dir>/enriched_art/<hash>.jpg.
CREATE TABLE library_enriched_art (
  hash TEXT PRIMARY KEY REFERENCES library_art ON DELETE CASCADE,
  provider TEXT NOT NULL,
  file_name TEXT NOT NULL,
  bytes INTEGER NOT NULL,
  width INTEGER NOT NULL,
  height INTEGER NOT NULL,
  created_at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX library_enriched_art_created
  ON library_enriched_art(created_at_ms ASC);

-- Enriched artwork bindings for albums and single tracks (generic albums).
-- Preserved across rescans unless Priority 1 embedded or sidecar art appears.
CREATE TABLE library_album_enriched_art (
  album_id INTEGER PRIMARY KEY REFERENCES library_albums ON DELETE CASCADE,
  hash TEXT NOT NULL REFERENCES library_art ON DELETE CASCADE,
  lookup_key TEXT NOT NULL,
  updated_at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX library_album_enriched_art_hash
  ON library_album_enriched_art(hash);

CREATE TABLE library_track_enriched_art (
  track_id INTEGER PRIMARY KEY REFERENCES library_tracks ON DELETE CASCADE,
  hash TEXT NOT NULL REFERENCES library_art ON DELETE CASCADE,
  lookup_key TEXT NOT NULL,
  updated_at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX library_track_enriched_art_hash
  ON library_track_enriched_art(hash);
