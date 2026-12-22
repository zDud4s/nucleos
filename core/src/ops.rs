//! The live operations feed of the diagrams (diagramas vivos §4.2, §4.3, §4.5). This header is the
//! wire contract `shell/src/diagrams/common/opsTypes.ts` reads.
//!
//! **`GET /ops/live[?since=<seq>]`** — NDJSON, one object per line, told apart by `t`:
//! - `{"t":"snapshot", ...}` — the body of `/ops/snapshot`, flat. First line when `since` is absent,
//!   is ahead of the log or is more than [`hub::REPLAY_MAX`] rows behind it; also sent again to a
//!   reader that fell behind.
//! - `{"t":"transition","seq":n,"entity_kind":s,"id":s,"from":s|null,"to":s,"cause":s,
//!   "run_id":s|null,"at":rfc3339}` — one `state_transitions` row, in `seq` order. With a usable
//!   `since` the stream starts with every row after it and no snapshot.
//! - `{"t":"heartbeat"}` — after 15 s without another line.
//!
//! **`GET /ops/snapshot`** — `{"seq":n,"stages":[{"stage":s,"count":n,"oldest_age_s":n?,
//! "items":[{"id":s,"kind":s,"state":s,"age_s":n?,"label":s?,"cause":s?}]}]}`. `seq` is the highest
//! transition folded in. An item's `id` and `kind` are the `id` and `entity_kind` its transitions
//! carry. `cause` is why a stopped item waits: `approval`, `decision`, `queue`, `slot` or `held`;
//! `state` carries the same word for a reader that only looks there. `count` covers every item,
//! `items` at most [`snapshot::MAX_ITEMS`] of them.
//!
//! The snapshot also has the stages `waiting`, `gate` and `machine` ([`snapshot`]'s header), and
//! an item may carry `priority`.
//!
//! **`GET /ops/heavy`** — the JSON of `heavy.py status --json` as it is, cached for
//! [`heavy::TTL`]; 503 when `heavy.py` cannot answer.
//!
//! **`POST /ops/queue/prioritize`** — [`machine`]: moves one queued verify unit ahead or behind.

pub mod heavy;
pub mod hub;
pub mod machine;
pub mod machine_answers;
pub mod postgate_strip;
mod route;
pub mod snapshot;
pub mod waiting;

pub use route::routes;
