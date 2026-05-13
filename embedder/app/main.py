import math
import os
from contextlib import asynccontextmanager
from typing import Any, List, Optional

import numpy as np
from fastapi import FastAPI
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
    k: Optional[int] = Field(default=None, ge=2, le=50)
    target_per_cluster: int = Field(default=25, ge=5, le=100)


class ClusterResponse(BaseModel):
    k: int
    labels: List[int]
    centroids: List[List[float]]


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
        labels=labels.tolist(),
        centroids=km.cluster_centers_.tolist(),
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
        return EmotionResponse(
            model=EMOTION_MODEL,
            labels=EMOTION_LABELS,
            per_text=[],
            aggregate=[0.0] * len(EMOTION_LABELS),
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


class ThemeRequest(BaseModel):
    # Lyrics or any text describing the song. The caller is expected to
    # truncate to a reasonable length (BART tokenizer hard-caps at 1024).
    text: str = Field(..., min_length=1)


class ThemeResponse(BaseModel):
    model: str
    labels: List[str]
    scores: List[float]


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
        multi_label=True,
    )
    # raw["labels"] is sorted by score; we re-align to THEME_LABELS order so
    # downstream callers can index by position.
    by_label = dict(zip(raw["labels"], raw["scores"]))
    scores = [float(by_label.get(lbl, 0.0)) for lbl in THEME_LABELS]

    return ThemeResponse(
        model=THEME_MODEL,
        labels=THEME_LABELS,
        scores=scores,
    )
