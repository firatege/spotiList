-- Per-track theme classification scores from zero-shot NLI over lyrics.
--
-- Column order mirrors the THEME_LABELS list in `embedder/app/main.py` so
-- downstream consumers can pivot between (column array, scores list) without
-- ambiguity. Adding a label requires a new column + a fresh re-classify pass.
--
-- `had_lyrics = false` is the negative sentinel: we tried but `track_lyrics`
-- was empty or instrumental. Scores are all zero in that case. Sticky for
-- now, sweepable later via the computed_at index.

CREATE TABLE IF NOT EXISTS track_theme (
    spotify_track_id TEXT PRIMARY KEY REFERENCES tracks(spotify_track_id) ON DELETE CASCADE,
    heartbreak  REAL NOT NULL,
    love        REAL NOT NULL,
    party       REAL NOT NULL,
    protest     REAL NOT NULL,
    spiritual   REAL NOT NULL,
    nostalgia   REAL NOT NULL,
    loneliness  REAL NOT NULL,
    rebellion   REAL NOT NULL,
    hope        REAL NOT NULL,
    loss        REAL NOT NULL,
    had_lyrics  BOOLEAN NOT NULL,
    model       TEXT NOT NULL,
    computed_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS track_theme_computed_at_idx
    ON track_theme (computed_at);

CREATE INDEX IF NOT EXISTS track_theme_sentinel_idx
    ON track_theme (computed_at)
    WHERE had_lyrics = false;
