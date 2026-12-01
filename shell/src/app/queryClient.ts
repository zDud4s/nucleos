import { QueryClient } from "@tanstack/react-query";

/**
 * The one cache, with the house rules baked into its defaults.
 *
 * Every rule below is a product decision set once here so it cannot drift
 * across the shell's many hooks.
 */
export function createAppQueryClient(): QueryClient {
  return new QueryClient({
    defaultOptions: {
      queries: {
        /**
         * A hidden window does not poll.
         *
         * The shell lives in the tray for hours. The two queries that must keep
         * going when hidden (health probe, kill switch) opt in themselves in
         * `data/system.ts`.
         */
        refetchIntervalInBackground: false,

        /**
         * No retries on reads either.
         *
         * Polling *is* the retry: every read is on an interval (1.5–30 s). Default
         * retries with backoff would only delay the connection gate admitting the
         * daemon is unreachable.
         */
        retry: false,
      },
      mutations: {
        /**
         * A refusal is settled, and a retried write repeats an action asked for
         * once (`POST /jobs` retried after a 409 can make two jobs).
         */
        retry: false,
      },
    },
  });
}

/**
 * `placeholderData: keepPreviousData` is deliberately *not* a default here.
 *
 * Right for lists (a roster that blanks on every refetch flickers), wrong for
 * detail queries, where it would show the previous run's output under the
 * current run's title. Lists opt in one by one (`useProjects`, `useProposals`
 * in `data/system.ts`); details never do.
 */
