/** The daemon answers the living feed adds to the ring's: only the fields that are read. */

/** One row of `GET /runs?limit=100`. */
export interface LivingRunRow {
  id: number | string;
  project_id?: string | null;
  status?: string;
  created_at?: string | null;
  completed_at?: string | null;
  prompt_excerpt?: string | null;
  chat_title?: string | null;
  tree_job_id?: string | null;
}

/** The slice of `GET /runs/{id}` that says what a run is. */
export interface LivingRunDetail {
  part_of?: { node_title?: string | null; title?: string | null } | null;
  lineage?: { id: number | string }[] | null;
}

/** What is remembered of one looked-up run. */
export interface RunFacts {
  partOf: LivingRunDetail["part_of"];
  resumed: boolean;
  /** The prompt of the chain's first run, when this one continues another. */
  first: string | null;
}
