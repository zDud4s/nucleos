-- One pending distill_queue row per tree. Each tree cause (tree_landed, tree_failed, tree_parked,
-- branch_recovered) used to enqueue its own row, so one tree left several; the per-project day cap
-- never caught up. The enqueue path and the claim now coalesce; this closes the backlog that
-- already exists. The oldest pending row of a (project, tree) keeps its place; the others close
-- `done` with a `coalesced:` note, which neither the tree reads nor the model calls of the day
-- count (both need `error IS NULL`). Rows without a tree (jobs, chats, branch_landed) are untouched.
UPDATE distill_queue
   SET status = 'done',
       finished_at = strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now'),
       error = 'coalesced: superseded by an earlier row of the same tree'
 WHERE status = 'pending'
   AND tree_id IS NOT NULL
   AND id > (SELECT MIN(q.id) FROM distill_queue q
              WHERE q.status = 'pending'
                AND q.project_id = distill_queue.project_id
                AND q.tree_id = distill_queue.tree_id);
