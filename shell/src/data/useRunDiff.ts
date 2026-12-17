import { useQuery } from "@tanstack/react-query";
import { apiFetch, apiStream } from "./client";
import { keys } from "./keys";
import { POLL } from "./poll";

/** One changed file of a run, as `GET /runs/{id}/diff` lists it. `binary` carries 0/0. */
export interface RunDiffFile {
  path: string;
  added: number;
  removed: number;
  status: "added" | "modified" | "deleted" | "binary";
}

/** `GET /runs/{id}/diff`: the run's changes against the merge-base with its target branch. */
export interface RunDiff {
  v: 1;
  base: string;
  head: string;
  files: RunDiffFile[];
  /** More than 200 files changed; the rest are left out. */
  truncated: boolean;
}

/** One file's unified diff; `truncated` mirrors the `X-Truncated: 1` header (cut at 256 KB). */
export interface RunDiffText {
  text: string;
  truncated: boolean;
}

/**
 * The list of files a run changed.
 *
 * Polled at the page's own pace while the run is alive and not at all once it is over: a finished
 * run's diff does not move.
 */
export function useRunDiff(id: number, alive: boolean) {
  return useQuery({
    queryKey: keys.runs.diff(id),
    queryFn: () => apiFetch<RunDiff>(`/runs/${id}/diff`),
    refetchInterval: alive ? POLL.fast : false,
  });
}

/**
 * One file's diff. Asked for only once a file is selected (`path` is null until then), and polled
 * on the same terms as {@link useRunDiff}.
 */
export function useRunDiffFile(id: number, path: string | null, alive: boolean) {
  return useQuery({
    queryKey: keys.runs.diffFile(id, path ?? ""),
    enabled: path !== null,
    queryFn: async (): Promise<RunDiffText> => {
      // `apiStream` hands back the response, which is the only way to read `X-Truncated`.
      const res = await apiStream(`/runs/${id}/diff/file?path=${encodeURIComponent(path ?? "")}`);
      return { text: await res.text(), truncated: res.headers.get("X-Truncated") === "1" };
    },
    refetchInterval: alive ? POLL.fast : false,
  });
}
