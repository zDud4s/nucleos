import { useQuery } from "@tanstack/react-query";
import { apiFetch } from "./client";
import { keys } from "./keys";

/**
 * What is happening on a project's remote, in the daemon's own words.
 *
 * **Not `project-policy.ts`.** That one holds the three lists a project DECLARES about itself —
 * permissions, never executed. This one runs things: it asks which repository a project is, and
 * then sends `gh` at it.
 *
 * Three routes:
 *
 * | what                            | route                              |
 * |---------------------------------|------------------------------------|
 * | which repository this project is| `GET /projects/{id}/github-repo`   |
 * | open pull requests              | `POST /github/requests` `pr_list`  |
 * | the last CI runs                | `POST /github/requests` `run_list` |
 *
 * **The project-to-repository mapping is the daemon's.** Every typed read carries a repository as
 * `owner/name`; do not parse a remote URL into a slug here (`GET /projects/detect` takes a path and
 * belongs to the add-project wizard) — {@link useProjectRepo} reads the daemon's own mapping.
 *
 * **Nothing here is polled and nothing here retries.** Each spawns a subprocess — two of them a
 * network call. A failure is semantic: no token stays no token.
 */

/* ----------------------------------------------------------------- shapes -- */

/**
 * Which repository on GitHub a project is, or why there is no answer —
 * `github::ProjectRepo`, tagged on `state` by its `serde(tag)`.
 *
 * **Six arms and not a nullable string, because the page must EXPLAIN an empty panel**, which is
 * otherwise indistinguishable from a repository without PRs. Five of the six are ordinary states
 * rather than faults, and each wants different advice.
 */
export type ProjectRepo =
  /** `origin` is a GitHub repository. `repo` is what a read is sent; `remote` is what it came from. */
  | { state: "known"; repo: string; remote: string }
  /** On the roster with no folder named — what `off` mode leaves behind, its root cleared. */
  | { state: "no_root" }
  /** A folder was named and is not there. */
  | { state: "root_missing"; root: string }
  /** The folder is there and git keeps nothing in it. Only `active` insists on a repository. */
  | { state: "not_a_repository"; root: string }
  /** A repository with no `origin`. A local-only project is a project. */
  | { state: "no_remote"; root: string }
  /** There is an `origin` and it is not a GitHub repository. */
  | { state: "not_github"; remote: string };

/**
 * The two listing reads this page makes, by their typed names.
 *
 * A union rather than `string`: `pr_view` and `run_logs` are graded `ReadsUntrusted` in the núcleo
 * — they latch a turn — and widening this type would reach past that boundary.
 */
export type ListingRead = "pr_list" | "run_list";

/**
 * What one `gh` invocation said — the `"ran"` shape of `POST /github/requests`.
 *
 * **`stdout` is PROSE and there is no structured form of it.** `--json` is in the núcleo's
 * `REFUSED_READ_FLAGS`, deliberately and not as an oversight, and so are `--limit` and `-L`: the
 * grading that lets `pr_list` be `ReadsOwn` leans on `gh`'s own thirty-row cap, which
 * `github.rs` calls *"not a performance detail, it is half of this grading"*. So a caller renders
 * this text and does not parse it.
 *
 * **A non-zero `exit_code` arrives here and not as a refusal**, because `gh` ran: a renamed
 * repository, a token without access, a network that is down. `output_tail` (stdout then stderr)
 * says why, so show it rather than the empty `stdout` when the code is not zero.
 */
export interface ReadOutcome {
  status: "ran";
  operation: string;
  /** `null` when the process was killed rather than exiting — a timeout tree-kill. */
  exit_code: number | null;
  /** Capped, redacted, and truncated at the START when the cap bites: the tail is where the error is. */
  stdout: string;
  /** stdout then stderr. What a person needs when `exit_code` is not zero. */
  output_tail: string;
}

/* ------------------------------------------------------------------ hooks -- */

/**
 * How long one answer serves every reader on the page that asked for it.
 *
 * Long enough that the readers one page mounts share a single subprocess, short enough that
 * leaving the page and coming back is still a fresh question. Not a poll: nothing re-asks when it
 * runs out; the next reader to mount does.
 */
const SHARED_BY_ONE_PAGE_MS = 30_000;

/**
 * Which repository on GitHub this project is — `GET /projects/{id}/github-repo`.
 *
 * Not polled: the read spawns git and `origin` rarely changes.
 *
 * A project the roster has never heard of is the one 404 here, and it stays an error. Everything
 * the filesystem and git can say is a 200 and an arm of {@link ProjectRepo}.
 */
export function useProjectRepo(projectId: string | null) {
  return useQuery({
    queryKey: keys.projects.githubRepo(projectId ?? ""),
    queryFn: () =>
      apiFetch<ProjectRepo>(`/projects/${encodeURIComponent(projectId ?? "")}/github-repo`),
    enabled: projectId !== null && projectId !== "",
    retry: false,
    // `origin` does not change while somebody reads the page, and this spawns git.
    refetchOnWindowFocus: false,
    // Several readers on one page ask (status line, remote, GitHub table). With `staleTime` 0 a
    // reader mounting a beat after the answer landed counted it stale and spawned git again.
    staleTime: SHARED_BY_ONE_PAGE_MS,
  });
}

/**
 * One listing read, run by the daemon with the token from Credential Manager.
 *
 * **A `useQuery` over a POST, and the verb is the núcleo's shape rather than this call's meaning.**
 * `POST /github/requests` is the one door both GitHub tools come through — the partition between
 * reading and acting is held by the parameter TYPES at the tool boundary, never by the transport —
 * so a read arrives as a POST carrying a `ReadOp`.
 *
 * **Keyed by the repository and not by the project**: two projects rooted at two worktrees of one
 * repository ask the same question and share the answer.
 *
 * `repo` of `null` is the "do not ask" case: with no repository there is no request to make.
 */
export function useGithubListing(op: ListingRead, repo: string | null) {
  return useQuery({
    queryKey: keys.github.listing(op, repo ?? ""),
    queryFn: () =>
      apiFetch<ReadOutcome>("/github/requests", {
        method: "POST",
        // Doubly named, and that is the wire shape: the route's body is `{op}` and the operation
        // itself is internally tagged on `op` as well.
        body: JSON.stringify({ op: { op, repo } }),
      }),
    enabled: repo !== null && repo !== "",
    retry: false,
    // **Load-bearing.** TanStack v5 refetches on window focus by default and `staleTime` is 0, so
    // without this every alt-tab back into the tray app spent two `gh` invocations and two GitHub
    // API calls: polling by another trigger. The one gesture that asks again is the button.
    refetchOnWindowFocus: false,
    // **And not on a second reader's mount either.** The Authority mode reads these listings from
    // three places that do not always subscribe in one commit; the later reader found the first
    // answer stale and ran `gh` again. The button still asks at once (`refetch` ignores `staleTime`).
    staleTime: SHARED_BY_ONE_PAGE_MS,
  });
}
