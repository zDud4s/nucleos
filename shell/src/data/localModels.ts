import { useQuery } from "@tanstack/react-query";
import { apiFetch } from "./client";
import { keys } from "./keys";

/**
 * The model names Ollama reports as pulled on this machine — `GET /config/local-models`. The list is
 * empty when Ollama is unreachable, which the picker treats like a failed request.
 */
export function useInstalledLocalModels() {
  return useQuery({
    queryKey: keys.system.localModels,
    queryFn: async (): Promise<{ installed?: string[] }> =>
      (await apiFetch<{ installed?: string[] } | undefined>("/config/local-models")) ?? {},
    select: (reading): string[] =>
      Array.isArray(reading.installed) ? reading.installed.filter((name) => typeof name === "string") : [],
    retry: false,
  });
}
