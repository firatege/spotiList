import math
import os
from collections import Counter
from contextlib import asynccontextmanager
from typing import Any, List, Optional

import hdbscan
import numpy as np
from fastapi import FastAPI, HTTPException
from pydantic import BaseModel, Field
from sentence_transformers import SentenceTransformer
from sklearn.cluster import KMeans
from transformers import pipeline

MODEL_NAME = os.getenv("MODEL_NAME", "sentence-transformers/all-MiniLM-L6-v2")
EMOTION_MODEL = os.getenv(
    "EMOTION_MODEL", "j-hartmann/emotion-english-distilroberta-base"
)
THEME_MODEL = os.getenv("THEME_MODEL", "facebook/bart-large-mnli")

EMOTION_LABELS = ["joy", "sadness", "anger", "fear", "surprise", "disgust", "neutral"]
# Frozen — the order is mirrored by `track_theme` table columns in migration
# 0009. Adding a label requires a new column; renaming requires a migration.
THEME_LABELS = [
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
]

state: dict[str, Any] = {"model": None, "emotion": None, "theme": None}


@asynccontextmanager
async def lifespan(_: FastAPI):
    state["model"] = SentenceTransformer(MODEL_NAME)
    state["emotion"] = pipeline(
        "text-classification",
        model=EMOTION_MODEL,
        top_k=None,
        truncation=True,
        max_length=256,
    )
    state["theme"] = pipeline(
        "zero-shot-classification",
        model=THEME_MODEL,
    )
    yield
    state["model"] = None
    state["emotion"] = None
    state["theme"] = None


app = FastAPI(title="spoti embedder", lifespan=lifespan)


class EmbedRequest(BaseModel):
    texts: List[str] = Field(..., min_length=1, max_length=256)
    normalize: bool = True


class EmbedResponse(BaseModel):
    model: str
    dim: int
    embeddings: List[List[float]]


class ClusterRequest(BaseModel):
    embeddings: List[List[float]] = Field(..., min_length=2)
    # "hdbscan" finds clusters by density and produces a noise label (-1) for
    # outliers; "kmeans" forces every point into a centroid. Default hdbscan.
    algorithm: str = Field(default="hdbscan", pattern="^(hdbscan|kmeans)$")
    # kmeans-only
    k: Optional[int] = Field(default=None, ge=2, le=50)
    target_per_cluster: int = Field(default=25, ge=5, le=100)
    # hdbscan-only
    min_cluster_size: int = Field(default=8, ge=2, le=200)
    min_samples: Optional[int] = Field(default=None, ge=1, le=200)
    # When True, HDBSCAN noise points (-1) are reassigned to the nearest
    # cluster centroid instead of staying in the Wildcards bucket.
    reassign_noise: bool = Field(default=False)


class ClusterResponse(BaseModel):
    k: int
    algorithm: str
    labels: List[int]
    centroids: List[List[float]]
    # Number of tracks placed in the noise (-1) bucket. Always 0 for kmeans.
    noise_count: int


@app.get("/health")
def health():
    return {"ok": True, "model": MODEL_NAME, "ready": state["model"] is not None}


@app.post("/embed", response_model=EmbedResponse)
def embed(req: EmbedRequest):
    model = state["model"]
    assert model is not None, "model not loaded"
    vectors = model.encode(
        req.texts,
        normalize_embeddings=req.normalize,
        convert_to_numpy=True,
        show_progress_bar=False,
    )
    return EmbedResponse(
        model=MODEL_NAME,
        dim=int(vectors.shape[1]),
        embeddings=vectors.tolist(),
    )


@app.post("/cluster", response_model=ClusterResponse)
def cluster(req: ClusterRequest):
    x = np.asarray(req.embeddings, dtype=np.float32)
    n = x.shape[0]

    if req.algorithm == "kmeans":
        if req.k is not None:
            k = max(2, min(req.k, n - 1))
        else:
            # ceil(n / target_per_cluster), clamped to [3, 15]
            k = max(3, min(15, math.ceil(n / req.target_per_cluster)))
            k = min(k, n - 1)
        km = KMeans(n_clusters=k, n_init=10, random_state=42)
        labels = km.fit_predict(x)
        return ClusterResponse(
            k=k,
            algorithm="kmeans",
            labels=labels.tolist(),
            centroids=km.cluster_centers_.tolist(),
            noise_count=0,
        )

    # HDBSCAN: density-based, automatic k, points that don't belong to any
    # dense region land in label -1 (Wildcards / outliers).
    min_cluster_size = max(2, min(req.min_cluster_size, n - 1))
    clusterer = hdbscan.HDBSCAN(
        min_cluster_size=min_cluster_size,
        min_samples=req.min_samples,
        metric="euclidean",
    )
    labels_arr = clusterer.fit_predict(x)
    unique_labels = sorted({int(l) for l in labels_arr if int(l) >= 0})

    # If HDBSCAN produced 0 clusters (everything is noise), fall back to a
    # small k-means so the user gets *something* rather than one giant
    # Wildcards bucket.
    if not unique_labels:
        k = max(3, min(6, n - 1))
        km = KMeans(n_clusters=k, n_init=10, random_state=42)
        labels = km.fit_predict(x)
        return ClusterResponse(
            k=k,
            algorithm="kmeans-fallback",
            labels=labels.tolist(),
            centroids=km.cluster_centers_.tolist(),
            noise_count=0,
        )

    centroids: List[List[float]] = []
    for label in unique_labels:
        mask = labels_arr == label
        centroids.append(x[mask].mean(axis=0).tolist())

    noise_count = int((labels_arr == -1).sum())

    # Reassign noise points to nearest cluster centroid so nothing ends up
    # stranded in the Wildcards bucket.
    if req.reassign_noise and noise_count > 0:
        centroids_arr = np.asarray(centroids, dtype=np.float32)
        for i in range(len(labels_arr)):
            if labels_arr[i] == -1:
                dists = np.linalg.norm(centroids_arr - x[i], axis=1)
                labels_arr[i] = unique_labels[int(np.argmin(dists))]
        noise_count = 0
        # Recompute centroids after reassignment.
        centroids = []
        for label in unique_labels:
            mask = labels_arr == label
            centroids.append(x[mask].mean(axis=0).tolist())

    return ClusterResponse(
        k=len(unique_labels),
        algorithm="hdbscan",
        labels=[int(l) for l in labels_arr],
        centroids=centroids,
        noise_count=noise_count,
    )


class EmotionRequest(BaseModel):
    texts: List[str] = Field(..., min_length=1, max_length=512)
    weights: Optional[List[float]] = Field(default=None)


class EmotionResponse(BaseModel):
    model: str
    labels: List[str]
    per_text: List[List[float]]
    aggregate: List[float]


@app.post("/emotion", response_model=EmotionResponse)
def emotion(req: EmotionRequest):
    clf = state["emotion"]
    assert clf is not None, "emotion model not loaded"
    if req.weights is not None and len(req.weights) != len(req.texts):
        raise HTTPException(
            status_code=400,
            detail=(
                f"weights length ({len(req.weights)}) does not match "
                f"texts length ({len(req.texts)})"
            ),
        )

    raw = clf(req.texts)
    per_text: List[List[float]] = []
    for entries in raw:
        scores = {e["label"].lower(): float(e["score"]) for e in entries}
        per_text.append([scores.get(lbl, 0.0) for lbl in EMOTION_LABELS])

    arr = np.asarray(per_text, dtype=np.float32)
    if req.weights is not None:
        w = np.asarray(req.weights, dtype=np.float32)
        w = np.maximum(w, 0.0)
        if w.sum() <= 0:
            w = np.ones_like(w)
        agg = (arr * w[:, None]).sum(axis=0) / w.sum()
    else:
        agg = arr.mean(axis=0)

    return EmotionResponse(
        model=EMOTION_MODEL,
        labels=EMOTION_LABELS,
        per_text=per_text,
        aggregate=agg.tolist(),
    )


class NameClustersRequest(BaseModel):
    # Each inner list = flat tag list for all tracks in that cluster.
    clusters: List[List[str]] = Field(..., min_length=1)
    top_k: int = Field(default=3, ge=1, le=10)


class ClusterName(BaseModel):
    terms: List[str]
    name: str


class NameClustersResponse(BaseModel):
    names: List[ClusterName]


@app.post("/name-clusters", response_model=NameClustersResponse)
def name_clusters(req: NameClustersRequest):
    n = len(req.clusters)
    cluster_counts = [Counter(tags) for tags in req.clusters]
    cluster_totals = [sum(c.values()) or 1 for c in cluster_counts]

    # Document frequency: how many clusters contain each term.
    df: Counter = Counter()
    for c in cluster_counts:
        for term in c:
            df[term] += 1

    names: List[ClusterName] = []
    for i, (counts, total) in enumerate(zip(cluster_counts, cluster_totals)):
        if not counts:
            names.append(ClusterName(terms=[], name=f"Cluster {i + 1}"))
            continue
        scores = {}
        for term, freq in counts.items():
            tf = freq / total
            # Smoothed IDF so single-cluster terms still score well.
            idf = math.log((n + 1) / (df[term] + 1)) + 1
            scores[term] = tf * idf
        top = sorted(scores, key=scores.__getitem__, reverse=True)[: req.top_k]
        names.append(ClusterName(terms=top, name=" · ".join(top)))

    return NameClustersResponse(names=names)


class ThemeRequest(BaseModel):
    # Lyrics or any text describing the song. The caller is expected to
    # truncate to a reasonable length (BART tokenizer hard-caps at 1024).
    text: str = Field(..., min_length=1)


class ThemeResponse(BaseModel):
    model: str
    labels: List[str]
    scores: List[float]


def _scores_for_raw(raw: dict) -> List[float]:
    by_label = dict(zip(raw["labels"], raw["scores"]))
    return [float(by_label.get(lbl, 0.0)) for lbl in THEME_LABELS]


@app.post("/theme", response_model=ThemeResponse)
def theme(req: ThemeRequest):
    clf = state["theme"]
    assert clf is not None, "theme model not loaded"

    # BART tokenizer hard-caps at 1024 tokens; truncate the raw text to a
    # safe character count so we don't hit "sequence length" errors. ~4 chars
    # per token average; 3500 chars ≈ ~900 tokens leaves headroom for the
    # hypothesis template.
    text = req.text[:3500]

    raw = clf(
        text,
        candidate_labels=THEME_LABELS,
        hypothesis_template="This song is about {}.",
        multi_label=False,
    )
    return ThemeResponse(
        model=THEME_MODEL,
        labels=THEME_LABELS,
        scores=_scores_for_raw(raw),
    )


class ThemeBatchRequest(BaseModel):
    # Up to 30 lyrics texts per call — keeps each BART batch well within
    # the 90-second reqwest timeout even on CPU-only pods.
    texts: List[str] = Field(..., min_length=1, max_length=30)


class ThemeBatchResponse(BaseModel):
    model: str
    labels: List[str]
    per_text: List[List[float]]


@app.post("/theme-batch", response_model=ThemeBatchResponse)
def theme_batch(req: ThemeBatchRequest):
    clf = state["theme"]
    assert clf is not None, "theme model not loaded"
    truncated = [t[:3500] for t in req.texts]
    raw_list = clf(
        truncated,
        candidate_labels=THEME_LABELS,
        hypothesis_template="This song is about {}.",
        multi_label=False,
    )
    # Pipeline returns a dict for a single string, list for multiple.
    if isinstance(raw_list, dict):
        raw_list = [raw_list]
    return ThemeBatchResponse(
        model=THEME_MODEL,
        labels=THEME_LABELS,
        per_text=[_scores_for_raw(r) for r in raw_list],
    )
