use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::db::Pool;
use crate::error::{AppError, AppResult};

#[derive(Debug, Serialize)]
pub struct EmbedRequest<'a> {
    pub texts: &'a [String],
    pub normalize: bool,
}

#[derive(Debug, Deserialize)]
pub struct EmbedResponse {
    pub model: String,
    pub dim: usize,
    pub embeddings: Vec<Vec<f32>>,
}

pub struct EmbedderClient {
    http: reqwest::Client,
    base_url: String,
}

impl EmbedderClient {
    pub fn new(http: reqwest::Client, base_url: String) -> Self {
        Self { http, base_url }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn embed(&self, texts: &[String]) -> AppResult<EmbedResponse> {
        let resp = self
            .http
            .post(format!("{}/embed", self.base_url))
            .json(&EmbedRequest {
                texts,
                normalize: true,
            })
            .send()
            .await?;
        if !resp.status().is_success() {
            let s = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::Upstream(format!(
                "embedder failed: {s}: {body}"
            )));
        }
        Ok(resp.json().await?)
    }

    pub async fn emotion(
        &self,
        texts: &[String],
        weights: Option<&[f32]>,
    ) -> AppResult<EmotionResponse> {
        let resp = self
            .http
            .post(format!("{}/emotion", self.base_url))
            .json(&EmotionRequest { texts, weights })
            .send()
            .await?;
        if !resp.status().is_success() {
            let s = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::Upstream(format!(
                "emotion failed: {s}: {body}"
            )));
        }
        Ok(resp.json().await?)
    }

    pub async fn name_clusters(
        &self,
        clusters: &[Vec<String>],
        top_k: usize,
    ) -> AppResult<NameClustersResponse> {
        let resp = self
            .http
            .post(format!("{}/name-clusters", self.base_url))
            .json(&NameClustersRequest { clusters, top_k })
            .send()
            .await?;
        if !resp.status().is_success() {
            let s = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::Upstream(format!(
                "name-clusters failed: {s}: {body}"
            )));
        }
        Ok(resp.json().await?)
    }

    pub async fn theme(&self, text: &str) -> AppResult<ThemeResponse> {
        let resp = self
            .http
            .post(format!("{}/theme", self.base_url))
            .json(&ThemeRequest { text })
            .send()
            .await?;
        if !resp.status().is_success() {
            let s = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::Upstream(format!("theme failed: {s}: {body}")));
        }
        Ok(resp.json().await?)
    }

    pub async fn theme_batch(&self, texts: Vec<String>) -> AppResult<ThemeBatchResponse> {
        let resp = self
            .http
            .post(format!("{}/theme-batch", self.base_url))
            .json(&ThemeBatchRequest { texts })
            .send()
            .await?;
        if !resp.status().is_success() {
            let s = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::Upstream(format!("theme-batch failed: {s}: {body}")));
        }
        Ok(resp.json().await?)
    }
}

#[derive(Debug, Serialize)]
pub struct EmotionRequest<'a> {
    pub texts: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weights: Option<&'a [f32]>,
}

#[derive(Debug, Deserialize)]
pub struct EmotionResponse {
    pub model: String,
    pub labels: Vec<String>,
    pub per_text: Vec<Vec<f32>>,
    pub aggregate: Vec<f32>,
}

#[derive(Debug, Serialize)]
pub struct ThemeRequest<'a> {
    pub text: &'a str,
}

#[derive(Debug, Deserialize)]
pub struct ThemeResponse {
    pub model: String,
    pub labels: Vec<String>,
    pub scores: Vec<f32>,
}

#[derive(Debug, Serialize)]
pub struct ThemeBatchRequest {
    pub texts: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ThemeBatchResponse {
    pub model: String,
    pub labels: Vec<String>,
    pub per_text: Vec<Vec<f32>>,
}

#[derive(Debug, Serialize)]
pub struct NameClustersRequest<'a> {
    pub clusters: &'a [Vec<String>],
    pub top_k: usize,
}

#[derive(Debug, Deserialize)]
pub struct NameClustersResponse {
    pub names: Vec<ClusterName>,
}

#[derive(Debug, Deserialize)]
pub struct ClusterName {
    pub terms: Vec<String>,
    pub name: String,
}

pub struct CachedEmbedding {
    pub track_id: String,
    pub embedding: Vec<f32>,
}

pub async fn fetch_cached(
    pool: &Pool,
    track_ids: &[String],
    model: &str,
) -> anyhow::Result<HashMap<String, Vec<f32>>> {
    if track_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT spotify_track_id, embedding FROM track_embeddings \
         WHERE model = $1 AND spotify_track_id = ANY($2)",
    )
    .bind(model)
    .bind(track_ids)
    .fetch_all(pool)
    .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for r in rows {
        let id: String = r.try_get("spotify_track_id")?;
        let emb: Vec<f32> = r.try_get("embedding")?;
        out.insert(id, emb);
    }
    Ok(out)
}

pub async fn upsert_many(
    pool: &Pool,
    model: &str,
    rows: &[(String, String, Vec<f32>)],
) -> anyhow::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for (id, text, emb) in rows {
        sqlx::query(
            "INSERT INTO track_embeddings (spotify_track_id, track_text, embedding, model) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (spotify_track_id) DO UPDATE SET \
                track_text = EXCLUDED.track_text, \
                embedding  = EXCLUDED.embedding, \
                model      = EXCLUDED.model, \
                updated_at = now()",
        )
        .bind(id)
        .bind(text)
        .bind(emb)
        .bind(model)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Cosine similarity for two vectors of identical length.
/// Embeddings produced by the embedder are already L2-normalized, so this
/// reduces to the dot product, but we don't rely on that.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}
