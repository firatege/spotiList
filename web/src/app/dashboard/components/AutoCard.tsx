"use client";

import type { AutoSummary } from "../types";

const isWildcards = (name: string) => name === "Wildcards";

export function AutoCard({
  p,
  saving,
  savedUrl,
  onOpen,
  onSave,
  onPickTrack,
}: {
  p: AutoSummary;
  saving: boolean;
  savedUrl: string | null;
  onOpen: () => void;
  onSave: () => void;
  onPickTrack: (id: string) => void;
}) {
  const wildcards = isWildcards(p.name);

  return (
    <div
      className={`rounded-xl border p-5 flex flex-col gap-3 ${
        wildcards
          ? "border-violet-800/60 bg-violet-950/20"
          : "border-zinc-800 bg-black/40"
      }`}
    >
      <div className="flex items-start justify-between gap-2">
        <button
          type="button"
          onClick={onOpen}
          className="flex-1 min-w-0 text-left rounded -m-1 p-1 hover:bg-zinc-900/60"
        >
          <div className="flex items-center gap-1.5 min-w-0">
            {wildcards && (
              <span className="text-violet-400 text-xs font-medium tracking-wide flex-shrink-0">
                ✦
              </span>
            )}
            <span
              className={`font-semibold capitalize truncate ${
                wildcards ? "text-violet-200" : "text-white"
              }`}
            >
              {p.name}
            </span>
          </div>
          <div className="text-xs text-zinc-500 mt-0.5">{p.track_count} tracks</div>
          {p.description && (
            <div
              className={`text-xs mt-1 line-clamp-2 ${
                wildcards ? "text-violet-400/70" : "text-zinc-500"
              }`}
            >
              {p.description}
            </div>
          )}
        </button>
        {savedUrl ? (
          <a
            href={savedUrl}
            target="_blank"
            rel="noopener"
            className="rounded-full bg-emerald-500 px-3 py-1 text-xs font-semibold text-black hover:bg-emerald-400 flex-shrink-0"
          >
            Open ↗
          </a>
        ) : (
          <button
            onClick={onSave}
            disabled={saving}
            className={`rounded-full border px-3 py-1 text-xs font-semibold disabled:opacity-50 disabled:cursor-not-allowed transition-colors flex-shrink-0 ${
              wildcards
                ? "border-violet-600 text-violet-400 hover:bg-violet-500/10"
                : "border-emerald-500 text-emerald-400 hover:bg-emerald-500/10"
            }`}
          >
            {saving ? "Saving…" : "Save"}
          </button>
        )}
      </div>
      <div className="flex flex-col gap-1">
        {p.sample.map((t) => (
          <button
            key={t.id}
            type="button"
            onClick={() => onPickTrack(t.id)}
            className="flex items-center gap-2 min-w-0 text-left rounded px-1 py-0.5 -mx-1 hover:bg-zinc-900/50"
          >
            {t.image_url && (
              /* eslint-disable-next-line @next/next/no-img-element */
              <img
                src={t.image_url}
                alt=""
                className="h-6 w-6 rounded object-cover flex-shrink-0"
              />
            )}
            <span className="text-zinc-300 text-xs truncate">
              {t.name}{" "}
              <span className="text-zinc-500">— {t.artists.join(", ")}</span>
            </span>
          </button>
        ))}
      </div>
    </div>
  );
}
