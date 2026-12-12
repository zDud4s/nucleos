import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch } from "./client";
import { keys } from "./keys";

/**
 * Each concurrency number's mode and live value — `GET /concurrency/capacity` (`capacity_auto.rs`).
 *
 * `fixed` uses the configured number as is; `auto` makes it the floor of a value the daemon floats up
 * to the hardware ceiling `H` while the broker reports slack. `value` is the effective number either
 * way, and the daemon's own: never recomputed here.
 */
export type CapacityMode = "fixed" | "auto";

/** One number: `slots`, `total`, `wave_workers`, or a project's override `slots:<project>`. */
export interface CapacityNumber {
  key: string;
  mode: CapacityMode;
  fixed: number;
  /** The hardware ceiling. */
  H: number;
  value: number;
  /** Epoch seconds of the last change of `value`, or null. */
  last_change: number | null;
  /** Why `value` is what it is (`up: …`, `down: …`, `fallback: snapshot stale`). */
  reason: string;
}

export interface CapacityReadout {
  heavy_dir: string | null;
  at: number | null;
  snapshot: { ts: number; f: number } | null;
  fallback: string | null;
  probed: boolean;
  numbers: CapacityNumber[];
}

export function capacityPath(key: string): string {
  return `/concurrency/capacity/${encodeURIComponent(key)}`;
}

export function useCapacity() {
  return useQuery({
    queryKey: keys.concurrencyCapacity,
    queryFn: () => apiFetch<CapacityReadout>("/concurrency/capacity"),
  });
}

/**
 * Stores one number's mode — `PUT /concurrency/capacity/{key}` with `{ mode }`, which writes the
 * number's `<field>_mode` setting. `retry: false`: a refusal is settled, and what is stored is the
 * daemon's answer, so the readout is refetched, never written here.
 */
export function useSetCapacityMode() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ key, mode }: { key: string; mode: CapacityMode }) =>
      apiFetch<void>(capacityPath(key), { method: "PUT", body: JSON.stringify({ mode }) }),
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.concurrency });
    },
  });
}
