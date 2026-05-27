//! Theme classification — zero-shot NLI over cached lyrics produces a 10-D
//! probability distribution over a fixed thematic label set (heartbreak,
//! love, party, protest, spiritual, nostalgia, loneliness, rebellion, hope,
//! loss). Per-track caches in `track_theme`. Tracks without usable lyrics
//! get a sentinel row (`had_lyrics = false`, all zeros) so we don't retry.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::db::Pool;
use crate::embeddings::EmbedderClient;
use crate::error::AppResult;

/// Frozen label list — order must match `THEME_LABELS` in
/// `embedder/app/main.py` and the column order in migration `0009`.
pub const THEME_LABELS: [&str; 10] = [
    "heartbreak",
    "love",
    "party",
    "protest",
    "spiritual",
    "nostalgia",
    "loneliness",
    "rebellion",
    "hope",
    "loss",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeVec {
    pub heartbreak: f32,
    pub love: f32,
    pub party: f32,
    pub protest: f32,
    pub spiritual: f32,
    pub nostalgia: f32,
    pub loneliness: f32,
    pub rebellion: f32,
    pub hope: f32,
    pub loss: f32,
    pub had_lyrics: bool,
}

impl ThemeVec {
    /// 10-D ordered score vector, in `THEME_LABELS` order. Useful for
    /// concatenating into a composite vibe vector during clustering.
    pub fn as_array(&self) -> [f32; 10] {
        [
            self.heartbreak,
            self.love,
            self.party,
            self.protest,
            self.spiritual,
            self.nostalgia,
            self.loneliness,
            self.rebellion,
            self.hope,
            self.loss,
        ]
    }

    pub(crate) fn zero_pub(had_lyrics: bool) -> Self {
        Self::zero(had_lyrics)
    }

    fn zero(had_lyrics: bool) -> Self {
        Self {
            heartbreak: 0.0,
            love: 0.0,
            party: 0.0,
            protest: 0.0,
            spiritual: 0.0,
            nostalgia: 0.0,
            loneliness: 0.0,
            rebellion: 0.0,
            hope: 0.0,
            loss: 0.0,
            had_lyrics,
        }
    }
}

pub struct ThemeClient {
    embedder: Arc<EmbedderClient>,
    db: Pool,
}

impl ThemeClient {
    pub fn new(embedder: Arc<EmbedderClient>, db: Pool) -> Self {
        Self { embedder, db }
    }

    /// Returns a positive theme vector if lyrics exist + classifier succeeds,
    /// otherwise `Ok(None)` (and writes a `had_lyrics = false` sentinel so we
    /// don't retry). The Spotify track must already be present in `tracks`
    /// (FK constraint via `track_theme`).
    pub async fn ensure_theme(&self, spotify_track_id: &str) -> AppResult<Option<ThemeVec>> {
        if let Some(cached) = self.cached(spotify_track_id).await? {
            if !cached.had_lyrics {
                return Ok(None);
            }
            return Ok(Some(cached));
        }

        let Some(lyrics_text) = self.lyrics_for(spotify_track_id).await? else {
            // No usable lyrics — write sentinel, return None.
            self.store(spotify_track_id, &ThemeVec::zero(false), "none")
                .await?;
            return Ok(None);
        };

        let resp = self.embedder.theme(&lyrics_text).await?;
        let vec = build_vec(&resp);
        self.store(spotify_track_id, &vec, &resp.model).await?;
        Ok(Some(vec))
    }

    /// Returns the plain (or synced, stripped of timestamps) lyrics text if
    /// `track_lyrics` has anything usable for this track. Returns None for
    /// instrumental or missing rows.
    async fn lyrics_for(&self, id: &str) -> AppResult<Option<String>> {
        let row = sqlx::query(
            "SELECT plain, synced, instrumental FROM track_lyrics \
             WHERE spotify_track_id = $1",
        )
        .bind(id)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| crate::error::AppError::Internal(e.into()))?;
        let Some(r) = row else { return Ok(None) };

        let instrumental: bool = r.try_get("instrumental").unwrap_or(false);
        if instrumental {
            return Ok(None);
        }
        let plain: Option<String> = r.try_get("plain").ok().flatten();
        if let Some(p) = plain {
            if !p.trim().is_empty() {
                return Ok(Some(p));
            }
        }
        let synced: Option<String> = r.try_get("synced").ok().flatten();
        if let Some(s) = synced {
            let stripped = strip_synced_timestamps(&s);
            if !stripped.trim().is_empty() {
                return Ok(Some(stripped));
            }
        }
        Ok(None)
    }

    async fn cached(&self, id: &str) -> AppResult<Option<ThemeVec>> {
        let row = sqlx::query(
            "SELECT heartbreak, love, party, protest, spiritual, nostalgia, \
                    loneliness, rebellion, hope, loss, had_lyrics \
             FROM track_theme WHERE spotify_track_id = $1",
        )
        .bind(id)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| crate::error::AppError::Internal(e.into()))?;
        Ok(row.map(|r| ThemeVec {
            heartbreak: r.get("heartbreak"),
            love: r.get("love"),
            party: r.get("party"),
            protest: r.get("protest"),
            spiritual: r.get("spiritual"),
            nostalgia: r.get("nostalgia"),
            loneliness: r.get("loneliness"),
            rebellion: r.get("rebellion"),
            hope: r.get("hope"),
            loss: r.get("loss"),
            had_lyrics: r.get("had_lyrics"),
        }))
    }

    pub(crate) async fn store(&self, id: &str, v: &ThemeVec, model: &str) -> AppResult<()> {
        sqlx::query(
            "INSERT INTO track_theme \
                (spotify_track_id, heartbreak, love, party, protest, spiritual, \
                 nostalgia, loneliness, rebellion, hope, loss, had_lyrics, \
                 model, computed_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, now()) \
             ON CONFLICT (spotify_track_id) DO UPDATE SET \
                heartbreak = EXCLUDED.heartbreak, \
                love = EXCLUDED.love, \
                party = EXCLUDED.party, \
                protest = EXCLUDED.protest, \
                spiritual = EXCLUDED.spiritual, \
                nostalgia = EXCLUDED.nostalgia, \
                loneliness = EXCLUDED.loneliness, \
                rebellion = EXCLUDED.rebellion, \
                hope = EXCLUDED.hope, \
                loss = EXCLUDED.loss, \
                had_lyrics = EXCLUDED.had_lyrics, \
                model = EXCLUDED.model, \
                computed_at = now()",
        )
        .bind(id)
        .bind(v.heartbreak)
        .bind(v.love)
        .bind(v.party)
        .bind(v.protest)
        .bind(v.spiritual)
        .bind(v.nostalgia)
        .bind(v.loneliness)
        .bind(v.rebellion)
        .bind(v.hope)
        .bind(v.loss)
        .bind(v.had_lyrics)
        .bind(model)
        .execute(&self.db)
        .await
        .map_err(|e| crate::error::AppError::Internal(e.into()))?;
        Ok(())
    }
}

/// Build a ThemeVec from parallel label+score slices. Used for both single
/// and batch responses so the label ordering never needs to match exactly.
pub(crate) fn build_vec_from_scores(labels: &[String], scores: &[f32]) -> ThemeVec {
    let mut by_label = std::collections::HashMap::with_capacity(labels.len());
    for (label, &score) in labels.iter().zip(scores.iter()) {
        by_label.insert(label.as_str(), score);
    }
    let get = |name: &str| by_label.get(name).copied().unwrap_or(0.0);
    ThemeVec {
        heartbreak: get("heartbreak"),
        love: get("love"),
        party: get("party"),
        protest: get("protest"),
        spiritual: get("spiritual"),
        nostalgia: get("nostalgia"),
        loneliness: get("loneliness"),
        rebellion: get("rebellion"),
        hope: get("hope"),
        loss: get("loss"),
        had_lyrics: true,
    }
}

/// Index `THEME_LABELS` into the embedder response by label name to insulate
/// against ordering drift between client and server.
fn build_vec(resp: &crate::embeddings::ThemeResponse) -> ThemeVec {
    build_vec_from_scores(&resp.labels, &resp.scores)
}

/// Strip `[mm:ss.xx]` markers from LRC-format synced lyrics so the classifier
/// sees only the lyric text.
pub(crate) fn strip_synced_timestamps(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_bracket = false;
    for c in s.chars() {
        match c {
            '[' => in_bracket = true,
            ']' => in_bracket = false,
            _ if !in_bracket => out.push(c),
            _ => {}
        }
    }
    out
}
