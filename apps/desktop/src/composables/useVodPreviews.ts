import { invoke } from "@tauri-apps/api/core";
import type { Vod } from "@/lib/vod";
import type { VodPreviews } from "@/lib/vodPreviews";

// Twitch publishes a storyboard a few minutes after a broadcast ends, so "none" is retried
export const PREVIEW_RETRY_MS = 5 * 60_000;
// a recording's storyboard grows by a tile every few seconds, so it is fetched again this often
export const RECORDING_PREVIEW_TTL_MS = 60_000;

type PreviewTarget = Pick<Vod, "platform" | "id" | "channel"> & { isRecording?: boolean };

interface Entry {
  previews: VodPreviews | null;
  fetchedAt: number;
}

const cache = new Map<string, Entry>();
const pending = new Map<string, Promise<VodPreviews | null>>();

const keyOf = (vod: PreviewTarget) => `${vod.platform}:${vod.id}`;

function isFresh(entry: Entry, isRecording: boolean): boolean {
  const age = Date.now() - entry.fetchedAt;
  if (!entry.previews) return age < PREVIEW_RETRY_MS;
  return !isRecording || age < RECORDING_PREVIEW_TTL_MS;
}

/**
 * @brief Seek-bar thumbnails of a VOD, fetched once and shared by every bar showing it
 *
 * Resolves to null when the platform has none (yet) or the request fails.
 */
export function loadVodPreviews(vod: PreviewTarget): Promise<VodPreviews | null> {
  const key = keyOf(vod);
  const cached = cache.get(key);
  if (cached && isFresh(cached, !!vod.isRecording)) {
    return Promise.resolve(cached.previews);
  }
  const inFlight = pending.get(key);
  if (inFlight) return inFlight;

  const request = invoke<VodPreviews | null>("vod_previews", {
    platform: vod.platform,
    id: vod.id,
    channel: vod.channel,
  })
    // a failed refresh keeps the storyboard already loaded
    .catch(() => cached?.previews ?? null)
    .then((previews) => {
      cache.set(key, { previews: previews ?? null, fetchedAt: Date.now() });
      pending.delete(key);
      return previews ?? null;
    });
  pending.set(key, request);
  return request;
}

/** Test helper: forget every cached descriptor. */
export function __test_resetVodPreviews() {
  cache.clear();
  pending.clear();
}
