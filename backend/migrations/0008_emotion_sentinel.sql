-- Negative-cache semantics for track_emotion.
--
-- A row with comment_count = -1 means "we tried to fetch YouTube emotion for
-- this track and got nothing useful" (no match, no comments, or upstream
-- error). We persist these so subsequent syncs don't re-attempt them on every
-- run. Positive rows have comment_count >= 0.
--
-- An index on computed_at lets us cheaply sweep stale sentinels (>30 days) in
-- a future job if we want to retry them; for now sentinels are sticky.

CREATE INDEX IF NOT EXISTS track_emotion_computed_at_idx
    ON track_emotion (computed_at);

CREATE INDEX IF NOT EXISTS track_emotion_sentinel_idx
    ON track_emotion (computed_at)
    WHERE comment_count < 0;
