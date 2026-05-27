ALTER TABLE tracks ADD COLUMN IF NOT EXISTS artist_ids TEXT[] NOT NULL DEFAULT '{}';

CREATE TABLE IF NOT EXISTS artist_genres (
    artist_id  TEXT PRIMARY KEY,
    genres     TEXT[] NOT NULL DEFAULT '{}',
    fetched_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
