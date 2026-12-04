//! The project map (`/projects/{id}/map/*`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/projects/{id}/map", get(get_project_map))
        // Which specs a project has, so the extraction button can offer a list.
        .route("/projects/{id}/map/specs", get(get_project_map_specs))
        // One file's own declarations, fetched only when a file is opened; kept out of `map` so
        // that answer does not grow with the size of the project.
        .route("/projects/{id}/map/items", get(get_project_map_items))
        // POST and deliberately in no table in `auth.rs`: reading a map is free and a read-only key
        // buys it, while extracting spends a model, which that key never bought.
        .route("/projects/{id}/map/extract", post(post_project_map_extract))
        // The GET is in `READ_ONLY_ROUTES`; the POST is in no table because approving is the
        // owner's stamp. One id in the path and no bulk form: the list is approved line by line.
        .route(
            "/projects/{id}/map/decisions",
            get(get_project_map_decisions),
        )
        .route(
            "/projects/{id}/map/decisions/{decision}",
            post(post_project_map_decision),
        )
        // A GET in `READ_ONLY_ROUTES`: its own route so the pile is always reachable, not hidden
        // behind a query parameter on `map`.
        .route("/projects/{id}/map/silenced", get(get_project_map_silenced))
        // The only route here that reads git's history rather than its present. A GET in
        // `READ_ONLY_ROUTES`; separate from `map` because each call walks the history.
        .route("/projects/{id}/map/orphan", get(get_project_map_orphan))
        // The owner's verdict on one decision. In no table in `auth.rs`: a read-only key must not
        // be able to turn a model's green into the owner's. The id is in the body, not the path,
        // because a stamp is a new row about a decision already in the map and carries a verdict
        // and note.
        .route("/projects/{id}/map/stamps", post(post_project_map_stamp))
        // Which files a decision's code is. In no table in `auth.rs`: the whole map anchors to
        // these records, so a key that could write one could point every decision anywhere.
        .route("/projects/{id}/map/anchors", post(post_project_map_anchors))
        // Moving a module to another layer. In no table in `auth.rs`: a read-only key must not
        // rearrange the owner's architecture.
        .route("/projects/{id}/map/layers", post(post_project_map_layer))
        // Accepting today's graph as the new baseline. In no table in `auth.rs`, same reason.
        .route(
            "/projects/{id}/map/layers/baseline",
            post(post_project_map_layer_baseline),
        )
        // In no table in `auth.rs`: it spends a model per decision. It takes no id because the
        // triager's scope is everything unstamped; a caller must not choose which decisions run.
        .route("/projects/{id}/map/triage", post(post_project_map_triage))
}

/// The project's document slugs: the union of the spec folder (`on_disk`) and every slug the
/// table has ever extracted decisions from.
///
/// The table half is durable (spec files get renamed or archived); the folder half covers specs
/// with no decisions yet. [`crate::map::join::evidence`] uses the list to refuse a citation naming
/// a different document, so a lost slug silently degrades every anchor to ambiguous.
///
/// Sorted and deduplicated, which `map::join::join`'s determinism rests on.
pub(super) async fn document_slugs(
    state: &AppState,
    id: &str,
    on_disk: Vec<String>,
) -> Result<Vec<String>, StatusCode> {
    let mut all: std::collections::BTreeSet<String> = on_disk.into_iter().collect();
    all.extend(crate::map::store::slugs(&state.pool, id).await.map_err(
        |error| {
            tracing::warn!(%error, project_id = %id, "reading this project's document slugs failed");
            StatusCode::INTERNAL_SERVER_ERROR
        },
    )?);
    Ok(all.into_iter().collect())
}

/// The structure layer and the junction over it, in one answer.
///
/// Flattened so the fields the shell already reads (`modules`, `imports`, `unread`, `foreign`)
/// stay where they were and `junction` is additive.
#[derive(Serialize)]
pub(super) struct MapAnswer {
    #[serde(flatten)]
    pub(super) structure: crate::map::Structure,
    /// The boundary between the two sides of the product, computed from the same modules as
    /// `structure`; on this answer because it is on screen whenever the map is.
    pub(super) seam: crate::map::seam::Seam,
    /// Every module's layer, derived from `structure` and frozen on the first read. A read-only
    /// key's first read may freeze it: the freeze is a pure function of the tree.
    pub(super) layers: crate::map::layers::Layering,
    pub(super) junction: crate::map::join::Junction,
    /// Where each decision stands, by `decision_id`. A map and never a parallel array, because
    /// `junction.decisions` is re-sorted by this handler.
    pub(super) standings: std::collections::BTreeMap<i64, crate::map::stamp::Standing>,
    /// Header counts, tallied from exactly the standings above.
    pub(super) stamps: crate::map::stamp::StampCounts,
    /// What the triager said about each decision, by `decision_id`, only where it is still an
    /// answer about this map.
    ///
    /// [`crate::map::triage::reconcile`] drops judgements about decisions since stamped and ones
    /// whose `inputs_digest` no longer matches. A judgement whose digest cannot be computed (the
    /// anchors came back [`crate::map::stamp::Anchors::Failed`]) is kept with
    /// [`crate::map::triage::Held::checked`] `false`, so one git failure does not mark the whole
    /// backlog as never seen; see [`MapAnswer::git_would_not_answer`].
    pub(super) triage: std::collections::BTreeMap<i64, crate::map::triage::Held>,
    /// The triage pile counts, tallied in the same pass that built `triage`. Kept beside
    /// [`MapAnswer::stamps`] so `stamps` stays an independent check of these numbers.
    pub(super) triage_counts: crate::map::triage::TriageCounts,
    /// One fact about the whole reading: git would not answer.
    ///
    /// `map::stamp::digest` is all-or-nothing and this route calls it once for every decision's
    /// anchors, so a git failure takes every settled stamp to
    /// [`crate::map::stamp::Lapse::Unreadable`] at once; this flag lets the shell say so once.
    /// It is [`crate::map::stamp::Anchors::Failed`] and nothing else: a project with no git
    /// repository leaves it `false` and gets [`crate::map::stamp::Watch::NoRepository`] instead.
    /// A decision with no anchor paths never asks git and stays
    /// [`crate::map::stamp::Watch::NoAnchor`].
    pub(super) git_would_not_answer: bool,
    /// What `junction.decisions` is sorted by, and how far that sort can see: decisions behind the
    /// window tie, so a panel must show [`crate::map::recency::Recency::window`] with the order.
    pub(super) recency: crate::map::recency::Recency,
    /// When this project's triager last answered anything, or `null` if it never has.
    ///
    /// Deliberately unfiltered by staleness and standing (see
    /// [`crate::map::store::last_triaged`]), so `null` means the triager never ran.
    pub(super) last_triaged_at: Option<String>,
}

/// The project's whole graph: modules, imports, and what the approved decisions do or do not
/// anchor to. Derived on every request, never stored.
///
/// The three axes (`junction`, `standings`, `triage`) are never merged into one number: the
/// triager's *silenced* is a claim about the triager, and a green is the owner's. The join is
/// computed here, not by the shell. Nothing here filters on `approved_at`;
/// [`crate::map::store::approved`] already does. A missing folder is a 404 and a failed query a
/// 500 (see [`project_junction`]).
pub(super) async fn get_project_map(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<MapAnswer>, StatusCode> {
    let root = resolve_read_root(&state, &id, None).await?;
    let (structure, mut junction) = project_junction(&state, &id, root.clone()).await?;
    let layers = project_layers(&state, &id, &structure).await?;

    // Re-reads sources `structure` already opened, to avoid holding every file in memory.
    // `spawn_blocking` because it is file IO.
    let seam = {
        let root = root.clone();
        let modules = structure.modules.clone();
        tokio::task::spawn_blocking(move || crate::map::seam::seam(&root, &modules))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .map_err(|error| {
                tracing::warn!(%error, project_id = %id, "reading the seam failed");
                StatusCode::INTERNAL_SERVER_ERROR
            })?
    };

    // The same reading `POST /map/triage` shows the model; see [`anchor_digests`].
    let (readings, anchors) = anchor_digests(&root, &junction.decisions).await;

    // The same ordering call `POST /map/triage` makes before its sweep.
    let walked = crate::map::recency::walk(&root).await;
    let recency = crate::map::recency::order(&mut junction.decisions, &walked);

    let stamped = crate::map::store::stamps(&state.pool, &id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "project map stamps failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let latest: std::collections::BTreeMap<i64, &crate::map::store::Stamp> = stamped
        .iter()
        .map(|stamp| (stamp.decision_id, stamp))
        .collect();

    // Read separately from the judgements: a run whose answers have all gone stale would
    // otherwise look like a project that never ran.
    let last_triaged_at = crate::map::store::last_triaged(&state.pool, &id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading the last triage run failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    // The whole pile, stale rows included; staleness is decided below, where the repository
    // reading is held (see `Judged`).
    let answered = crate::map::store::judgements(&state.pool, &id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading the triage pile failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let mut stored: std::collections::BTreeMap<i64, crate::map::store::Judged> = answered
        .into_iter()
        .map(|judged| (judged.decision_id, judged))
        .collect();

    // One clock for the whole answer, so the header total is true at a single instant.
    let now = chrono::Utc::now();
    let mut standings = std::collections::BTreeMap::new();
    // Judgements that survived the staleness test; `map::triage::reconcile` applies the
    // standing filter afterwards.
    let mut current = Vec::new();
    for anchored in &junction.decisions {
        let anchors = anchor_reading(&readings, anchored.decision_id);
        standings.insert(
            anchored.decision_id,
            crate::map::stamp::standing(
                latest.get(&anchored.decision_id).copied(),
                crate::map::stamp::Anchoring {
                    current: anchors,
                    named: anchored.modules.len(),
                    // Only an explicit declaration counts, not a section merely named; see
                    // `Watch::Guessed`.
                    declared: anchored.anchor == crate::map::join::Anchor::Declared,
                },
                now,
            ),
        );

        // The digest is computed only for decisions that have a judgement, keeping the cost
        // proportional to the pile. The `Evidence` is the same one `POST /map/triage` builds.
        if let Some(judged) = stored.remove(&anchored.decision_id) {
            // With `Anchors::Failed` there is no digest to compare (every stored judgement would
            // mismatch the `git-failed` tag), so keep the judgement marked unchecked, as
            // `POST /map/triage` skips such a decision.
            if matches!(anchors, crate::map::stamp::Anchors::Failed) {
                current.push(crate::map::triage::Held {
                    checked: false,
                    judged,
                });
                continue;
            }
            let digest = crate::map::triage::inputs_digest(crate::map::triage::Evidence {
                decision: anchored,
                anchors,
            });
            if crate::map::triage::is_current(&judged.inputs_digest, &digest) {
                current.push(crate::map::triage::Held {
                    checked: true,
                    judged,
                });
            }
        }
    }

    let stamps = crate::map::stamp::counts(&standings.values().cloned().collect::<Vec<_>>());
    // Filter and tally in one pass, so the map and its counts cannot disagree.
    let crate::map::triage::Reconciled {
        judgements: triage,
        counts: triage_counts,
    } = crate::map::triage::reconcile(&standings, &stamps, current);
    // The two header counts come from `standings` and the join; they agree only if the loop
    // above produced one standing per approved decision. A test asserts it too.
    debug_assert_eq!(
        stamps.decisions, junction.counts.decisions,
        "one standing per approved decision, or the header disagrees with itself"
    );

    Ok(Json(MapAnswer {
        structure,
        seam,
        layers,
        junction,
        standings,
        stamps,
        triage,
        triage_counts,
        git_would_not_answer: anchors == crate::map::stamp::Anchors::Failed,
        recency,
        last_triaged_at,
    }))
}

/// Every decision's anchor code as it stands now, from ONE `git ls-files` for the union of their
/// paths. Shared by `GET /map` and `POST /map/triage` so both see one derivation.
///
/// One call rather than one per decision: ~350 process spawns per map read is too slow, and the
/// union's argv approaches the Windows 32 767-character limit, so the chunking in
/// `map::stamp::digest` is load-bearing. The result must equal the per-decision loop's: slice
/// **by path**, never by git's answer order, and a decision with no anchor paths gets `Some("")`
/// without consulting git (so a git failure leaves it on `Watch::NoAnchor`).
///
/// Returns the per-decision readings and the union call's own result; the second is not derivable
/// from the first, since only the union call knows git failed.
pub(super) async fn anchor_digests(
    root: &std::path::Path,
    decisions: &[crate::map::join::Anchored],
) -> (
    std::collections::BTreeMap<i64, crate::map::stamp::Anchors>,
    crate::map::stamp::Anchors,
) {
    // `watched`, not `modules`: a stamp keeps watching recorded files after the comment that
    // named them is deleted.
    let per_decision_watched: std::collections::BTreeMap<i64, Vec<String>> = decisions
        .iter()
        .map(|anchored| (anchored.decision_id, anchored.watched()))
        .collect();
    let mut union: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for paths in per_decision_watched.values() {
        union.extend(paths.iter().map(String::as_str));
    }
    let union: Vec<String> = union.into_iter().map(str::to_owned).collect();
    let anchors = crate::map::stamp::digest(root, &union).await;
    // Parsed once, not once per decision.
    let tracked = match &anchors {
        crate::map::stamp::Anchors::Computed(text) => Some(crate::map::stamp::parse(text)),
        _ => None,
    };

    let mut per_decision = std::collections::BTreeMap::new();
    for anchored in decisions {
        // No anchor paths is `Computed("")` whatever git did (`digest` never asks git for an
        // empty list), so such decisions stay on `Watch::NoAnchor`, not `Watch::NoRepository`.
        let watched = per_decision_watched
            .get(&anchored.decision_id)
            .expect("every decision was given a watched set just above");
        let current = if watched.is_empty() {
            crate::map::stamp::Anchors::Computed(String::new())
        } else {
            match (&anchors, &tracked) {
                (crate::map::stamp::Anchors::Computed(_), Some(tracked)) => {
                    crate::map::stamp::Anchors::Computed(crate::map::stamp::canonical(
                        watched.iter().filter_map(|path| {
                            tracked
                                .get(path.as_str())
                                .map(|blob| (path.as_str(), blob.as_str()))
                        }),
                    ))
                }
                (crate::map::stamp::Anchors::NoRepository, _) => {
                    crate::map::stamp::Anchors::NoRepository
                }
                _ => crate::map::stamp::Anchors::Failed,
            }
        };
        per_decision.insert(anchored.decision_id, current);
    }
    (per_decision, anchors)
}

/// The anchor reading of one decision, or [`crate::map::stamp::Anchors::Failed`] if it has none.
///
/// Unreachable by construction ([`anchor_digests`] fills every decision), but a fallback beats a
/// panic or a dropped decision. `Failed` is the safe wrong value: a stamp reads as unreadable
/// rather than green, and a judgement against it goes stale once git answers.
pub(super) fn anchor_reading(
    readings: &std::collections::BTreeMap<i64, crate::map::stamp::Anchors>,
    decision_id: i64,
) -> &crate::map::stamp::Anchors {
    const UNREADABLE: crate::map::stamp::Anchors = crate::map::stamp::Anchors::Failed;
    readings.get(&decision_id).unwrap_or(&UNREADABLE)
}

/// The structure layer and the approved decisions read against it, for the two routes that need
/// both (`GET /map` and `POST /map/stamps`).
///
/// One function so both derive the same anchor set; otherwise a stamp could be written against
/// one set and expire against another. The file walk runs on `spawn_blocking`. A missing folder
/// is a 404 (the owner's doing) and a failed query a 500.
pub(super) async fn project_junction(
    state: &AppState,
    id: &str,
    root: PathBuf,
) -> Result<(crate::map::Structure, crate::map::join::Junction), StatusCode> {
    let walked = tokio::task::spawn_blocking(move || {
        let structure = crate::map::structure(&root)?;
        // Slugs, not paths: `join` checks a citation's candidate against the slug a decision row
        // carries.
        let slugs: Vec<String> = crate::map::intent::specs_in(&root)
            .iter()
            .map(|path| crate::map::intent::spec_slug(path))
            .collect();
        Ok::<_, std::io::Error>((structure, slugs))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let (structure, spec_slugs) = walked.map_err(|error| {
        // A renamed or deleted folder is the owner's doing, and `ls`/`cat`/`grep`/`blame` also
        // answer 404 for it.
        if error.kind() == std::io::ErrorKind::NotFound {
            return StatusCode::NOT_FOUND;
        }
        tracing::warn!(%error, project_id = %id, "project map failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let decisions = crate::map::store::approved(&state.pool, id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "project map decisions failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    let spec_slugs = document_slugs(state, id, spec_slugs).await?;

    // Read before `join`, which needs them to treat a recorded file as claimed.
    let records = crate::map::store::anchors(&state.pool, id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading the recorded anchors failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    let junction = crate::map::join::join(
        &decisions,
        &structure.modules,
        &structure.foreign,
        &spec_slugs,
        &records,
    );
    Ok((structure, junction))
}

/// Which specs this project has, as slugs ([`crate::map::intent::spec_slug`]) rather than paths,
/// the form `POST /map/extract` takes and decision rows carry. Empty is an answer, not an error.
/// Walks directories, so it runs on `spawn_blocking`.
pub(super) async fn get_project_map_specs(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<String>>, StatusCode> {
    let root = resolve_read_root(&state, &id, None).await?;
    tokio::task::spawn_blocking(move || {
        crate::map::intent::specs_in(&root)
            .iter()
            .map(|path| crate::map::intent::spec_slug(path))
            .collect::<Vec<_>>()
    })
    .await
    .map(Json)
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// What `GET …/map/items` is asked about: one file of the project.
#[derive(Deserialize)]
pub(super) struct MapItemsQuery {
    /// Relative to the project root, with forward slashes, as `GET /map` spells a module.
    pub(super) path: String,
}

/// What one file declares, and which of those things use each other.
///
/// A route of its own, not a field on `GET /map`, so that answer does not grow with the project.
///
/// The caller-supplied path is checked, never trusted: [`crate::inspect::resolved_within`] also
/// catches a junction inside the project that resolves outside it (path traversal).
///
/// A file this reader does not understand is a `200` with `reader: null` and no items, not a
/// `404`: *cannot read this language* differs from *no such file*.
pub(super) async fn get_project_map_items(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<MapItemsQuery>,
) -> Result<Json<crate::map::items::Items>, StatusCode> {
    let root = resolve_read_root(&state, &id, None).await?;

    // `spawn_blocking`: canonicalizes and reads a file.
    let asked = query.path.clone();
    tokio::task::spawn_blocking(move || {
        let full =
            crate::inspect::resolved_within(&root, &query.path).map_err(|error| match error {
                crate::inspect::InspectError::UnsafePath => StatusCode::BAD_REQUEST,
                _ => StatusCode::NOT_FOUND,
            })?;
        let source = std::fs::read_to_string(&full).map_err(|_| StatusCode::NOT_FOUND)?;
        Ok(crate::map::items::items(&asked, &source))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map(Json)
}

#[derive(Deserialize)]
pub(super) struct MapExtractBody {
    /// The document's filename without the extension ([`crate::map::intent::spec_slug`]). Not a
    /// path: a path would let a caller ask this route to read an arbitrary file.
    pub(super) spec_slug: String,
    pub(super) brain: String,
}

/// How many decisions one press of the triage button may put in front of a model.
///
/// A ceiling on a synchronous wait (one model call per decision), expected to be hit.
///
/// [`TriageReport::left_over`] is mandatory so a capped run never reads as having covered
/// everything. Repeated presses drain the backlog because a still-current judgement costs no
/// call. Which decisions go first is [`crate::map::recency`]'s order, not this constant's.
pub(super) const MAX_TRIAGE_BATCH: usize = 20;

/// Which brain the caller named, and nothing else.
///
/// Stricter than [`crate::chats::Brain::from_wire`], which reads anything unfamiliar as `Cloud`:
/// here an unknown value must not silently pick the brain that spends money and sends the
/// document off the machine.
pub(super) fn read_brain(value: &str) -> Option<crate::chats::Brain> {
    match value {
        "cloud" => Some(crate::chats::Brain::Cloud),
        "local" => Some(crate::chats::Brain::Local),
        _ => None,
    }
}

/// Ask a model what one spec decided, and leave the answer waiting for its owner.
///
/// Synchronous: it returns the list, so a cloud brain makes it a slow request.
///
/// Nothing here is approved; the list is recorded as a pile awaiting the owner.
///
/// A `local` request never becomes a cloud one: with no local model the refusal is 503 (the
/// request was well formed; this machine cannot serve it), not a fallback that would send the
/// document off the machine.
pub(super) async fn post_project_map_extract(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<MapExtractBody>,
) -> Result<Json<Vec<crate::map::store::Decision>>, StatusCode> {
    let brain = read_brain(&body.brain).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let root = resolve_read_root(&state, &id, None).await?;

    // `spawn_blocking`: walks directories and reads a file. An unknown slug and an unreadable
    // file are the same 404.
    let wanted = body.spec_slug.clone();
    let source = tokio::task::spawn_blocking(move || {
        let path = crate::map::intent::specs_in(&root)
            .into_iter()
            .find(|path| crate::map::intent::spec_slug(path) == wanted)?;
        std::fs::read_to_string(root.join(path)).ok()
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .ok_or(StatusCode::NOT_FOUND)?;

    // Declared here because `Extractor::Loopback` borrows it past the `match`.
    let local_model;
    let asked = match brain {
        crate::chats::Brain::Cloud => crate::map::intent::Extractor::Cli(state.runner.as_ref()),
        // `read_brain` only yields `cloud` or `local`; this arm only satisfies exhaustiveness.
        crate::chats::Brain::OpenRouter => {
            crate::map::intent::Extractor::Cli(state.runner.as_ref())
        }
        crate::chats::Brain::Local => {
            // Read per request so a changed model name needs no restart. The triage field is
            // reused as "the local model this machine has".
            let Some(model) = models_config().local_triage_model else {
                tracing::warn!(
                    project_id = %id,
                    spec = %body.spec_slug,
                    "the local brain was asked for and this machine has no local model configured"
                );
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            };
            local_model = model;
            crate::map::intent::Extractor::Loopback {
                client: &state.web.http,
                base_url: crate::execution::runner::OLLAMA_BASE_URL,
                model: &local_model,
            }
        }
    };

    let decisions = crate::map::intent::extract(asked, &body.spec_slug, &source)
        .await
        .map_err(|error| {
            // 502, not 500 or an empty list: "this spec decided nothing" would be a claim nobody
            // read the document to make.
            tracing::warn!(
                %error,
                project_id = %id,
                spec = %body.spec_slug,
                brain = %brain.as_str(),
                "the extraction run failed"
            );
            StatusCode::BAD_GATEWAY
        })?;

    crate::map::store::record(&state.pool, &id, &body.spec_slug, brain, &decisions)
        .await
        .map_err(|error| {
            tracing::warn!(
                %error,
                project_id = %id,
                spec = %body.spec_slug,
                "an extraction was read but could not be recorded"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    // The whole pile, not just this extraction.
    crate::map::store::pending(&state.pool, &id)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading the decision pile failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// What is waiting for this project's owner: the list `POST …/map/extract` returns, without a
/// model run, in [`crate::map::store::pending`] order (oldest extraction first).
///
/// An unregistered id is a 404, not an empty list. `resolve_project_root` never reads the
/// folder, so a project whose folder moved still has its pile.
pub(super) async fn get_project_map_decisions(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<crate::map::store::Decision>>, StatusCode> {
    resolve_project_root(&state, &id).await?;
    crate::map::store::pending(&state.pool, &id)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading the decision pile failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Everything this project's triager has silenced, and why.
///
/// A route of its own so the pile is always reachable. Deliberately filtered by neither standing,
/// staleness nor retirement (unlike `GET /map`): it answers *what the triager did*, and a stamp,
/// moved code or a retired decision must not erase a silencing from that record (retired is
/// reported on the row). Tests
/// `the_silenced_pile_still_shows_a_silencing_of_a_decision_that_was_later_stamped` and
/// `a_silencing_survives_the_decision_being_retired` pin this.
///
/// Returns every silencing ever written ([`crate::map::store::silencings`]), newest first with
/// ties by insertion order (sorted in SQL, where `id` is visible). Capped at
/// [`crate::map::store::SILENCED_PAGE`], with the uncapped total on the answer. Rows are
/// [`crate::map::store::Silencing`] unwrapped: a daemon-written reason can only appear in
/// `GET /map`'s `triage`, so no `machine_written` field belongs here.
///
/// An unregistered id is a 404; the folder is never read.
pub(super) async fn get_project_map_silenced(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<crate::map::store::SilencedPile>, StatusCode> {
    resolve_project_root(&state, &id).await?;

    crate::map::store::silencings(&state.pool, &id)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading the silenced pile failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// What `GET …/map/orphan` is asked about: one section of one document.
#[derive(Deserialize)]
pub(super) struct MapOrphanQuery {
    /// The document, as `map/specs` spells it and as a decision row carries it.
    pub(super) slug: String,
    /// The heading the decision was copied from, verbatim (`## 4.1 Três tipos de decisão`), so
    /// [`crate::map::join::section_number`] stays the one place that derives the number.
    pub(super) section: String,
}

/// Whether a decision with no code was never built, or lost the comment that anchored it.
///
/// `422` for a heading carrying no number ([`crate::map::join::Anchor::Unnumbered`]: no search
/// ran). Everything else is a `200` with one of [`crate::map::orphan::Orphan`]'s states, including
/// *could not look* when git would not answer. There is deliberately no refusal for a document
/// missing from disk: [`document_slugs`] takes slugs from the table first, so an archived or
/// renamed spec does not disable the guard.
pub(super) async fn get_project_map_orphan(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<MapOrphanQuery>,
) -> Result<Json<crate::map::orphan::Orphan>, StatusCode> {
    let root = resolve_read_root(&state, &id, None).await?;

    let Some(section) = crate::map::join::section_number(&query.section) else {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    };

    // `spawn_blocking`: reads a directory. Slugs, as in `project_junction`.
    let listing = root.clone();
    let on_disk: Vec<String> = tokio::task::spawn_blocking(move || {
        crate::map::intent::specs_in(&listing)
            .iter()
            .map(|path| crate::map::intent::spec_slug(path))
            .collect()
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let slugs = document_slugs(&state, &id, on_disk).await?;

    Ok(Json(
        crate::map::orphan::orphan(&root, &section, &query.slug, &slugs).await,
    ))
}

#[derive(Deserialize)]
pub(super) struct MapDecisionBody {
    /// `true` approves the line into the map; `false` retires it so it is not proposed again.
    /// Required, with no `serde(default)`: an omitted value must not decide for the client.
    pub(super) approved: bool,
}

/// The owner's answer to ONE line.
///
/// There is no bulk form: the list is approved line by line.
///
/// `204` when a row changed and `404` when none did. [`crate::map::store::decide`] returns `false`
/// for another project's line, an unknown id and an already-answered line; these are one answer
/// so a caller cannot probe which ids exist in projects it cannot see.
///
/// No `resolve_project_root`: `decide` filters on `project_id` itself, so an unregistered
/// project already gets the 404.
pub(super) async fn post_project_map_decision(
    State(state): State<AppState>,
    Path((id, decision)): Path<(String, i64)>,
    Json(body): Json<MapDecisionBody>,
) -> Result<StatusCode, StatusCode> {
    match crate::map::store::decide(&state.pool, &id, decision, body.approved).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, project_id = %id, decision, "answering a decision failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[derive(Deserialize)]
pub(super) struct MapStampBody {
    pub(super) decision_id: i64,
    /// The owner's verdict; [`crate::map::stamp::Verdict`]'s derived `Deserialize` refuses
    /// unknown values before the handler runs, matching the table's CHECK.
    pub(super) verdict: crate::map::stamp::Verdict,
    /// Obligatory on amber and optional otherwise. Defaults to `None`, never an empty string
    /// (the table stores *said nothing* as NULL).
    #[serde(default)]
    pub(super) note: Option<String>,
}

/// The owner's verdict on one decision.
///
/// The daemon computes the digest; the body has no field for one, so a client cannot mint a green
/// that never expires. The anchor set comes from [`project_junction`], the same reading `GET /map`
/// expires the stamp against.
///
/// - `204` when a row was written.
/// - `404` when nothing was written (another project's decision, unknown id, or an unapproved
///   line); one answer so a caller cannot probe ids in projects it cannot see.
/// - `400` for an amber with an empty note (the table's CHECK would otherwise surface as 500).
/// - `503` for a `settled` when git is present but would not answer (transient; try again). Other
///   verdicts take a NULL digest. A project with no git repository gets a `204`; see
///   [`crate::map::stamp::Anchors`].
///
/// The tree walk is deliberate and must not be replaced by a cheaper anchor derivation: the write
/// must derive the set exactly as the read expires it, or the stamp lapses immediately. A shell
/// may show the verdict optimistically but must not invent the `Standing`.
///
/// The decision is looked up here only to get its anchor set; `map::store::stamp` still enforces
/// `project_id`, `approved_at` and `retired_at` in SQL. Looking it up first also avoids answering
/// `503` for a decision that does not exist.
pub(super) async fn post_project_map_stamp(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<MapStampBody>,
) -> Result<StatusCode, StatusCode> {
    // `str::trim` is stricter than the CHECK (space, tab, CR, LF); being looser would turn a client
    // mistake into a 500.
    let note = body.note.as_deref();
    if body.verdict == crate::map::stamp::Verdict::Partial
        && !note.is_some_and(|note| !note.trim().is_empty())
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    let root = resolve_read_root(&state, &id, None).await?;
    let (_, junction) = project_junction(&state, &id, root.clone()).await?;
    let anchored = junction
        .decisions
        .iter()
        .find(|anchored| anchored.decision_id == body.decision_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    // `watched`, not `modules`; see `anchor_digests`.
    let anchors = anchored.watched();
    // A stamp never overwrites an anchor set the owner chose: it would demote the choice to a
    // guess from the source comments.
    let already_chosen = matches!(
        anchored.record.as_ref().map(|record| record.source),
        Some(crate::map::store::AnchorSource::Owner)
    );

    // `Anchored::modules`, never `foreign`: an expiry cannot be promised over files this map
    // cannot parse (see `Anchor::Declared`).
    let digest = match crate::map::stamp::digest(&root, &anchors).await {
        crate::map::stamp::Anchors::Computed(text) => Some(text),
        // No git repository is not a fault: the stamp is allowed and `''` is honest (nothing can
        // move). `Watch::NoRepository` carries the reason back out; a `503` would ask for a
        // retry that cannot succeed.
        crate::map::stamp::Anchors::NoRepository => Some(String::new()),
        crate::map::stamp::Anchors::Failed => None,
    };
    if digest.is_none() && body.verdict == crate::map::stamp::Verdict::Settled {
        tracing::warn!(
            project_id = %id,
            decision = body.decision_id,
            anchors = anchors.len(),
            "a green was asked for and git would not say what its anchors are, so it was refused"
        );
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }

    match crate::map::store::stamp(
        &state.pool,
        &id,
        body.decision_id,
        body.verdict,
        digest.as_deref(),
        note,
    )
    .await
    {
        Ok(true) => {
            // Written after the stamp lands; a failure here is logged and swallowed because the
            // verdict itself is recorded.
            if !already_chosen
                && let Err(error) = crate::map::store::record_anchor(
                    &state.pool,
                    &id,
                    body.decision_id,
                    &anchors,
                    crate::map::store::AnchorSource::Stamp,
                )
                .await
            {
                tracing::warn!(
                    %error,
                    project_id = %id,
                    decision = body.decision_id,
                    "the stamp landed and its anchor set could not be written down"
                );
            }
            Ok(StatusCode::NO_CONTENT)
        }
        // Reachable: the line may have been retired since the lookup above; the store decides.
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(
                %error,
                project_id = %id,
                decision = body.decision_id,
                verdict = body.verdict.as_str(),
                "stamping a decision failed"
            );
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[derive(Deserialize)]
pub(super) struct MapTriageBody {
    /// Which brain answers, as `POST /map/extract` takes it. No decision ids: the triager's scope
    /// is everything unstamped, and a caller must not choose which decisions run.
    pub(super) brain: String,
}

/// What one triage run did, and what it did not.
///
/// Counts, never a bare `204`: *ran and found nothing to do* differs from *ran and skipped
/// things*. The seven fields after [`Self::in_scope`] are exhaustive and disjoint, and a test
/// asserts they add up. All are counts, not flags, so a narrow run shows by how much.
#[derive(Debug, Default, Serialize)]
pub(super) struct TriageReport {
    /// Decisions in [`crate::map::stamp::Standing::Never`], the only ones the triager may look at.
    pub(super) in_scope: usize,
    /// Judged already, against inputs that have not moved since.
    pub(super) already_current: usize,
    /// Answered and written this run.
    pub(super) judged: usize,
    /// The model answered with something that was not a judgement, and a `flagged` row saying so
    /// was written (see [`crate::map::triage::unreadable_flag`]). Counted apart from
    /// [`Self::unanswered`]: this one points at the prompt, that one at the machine.
    pub(super) unreadable: usize,
    /// Nobody answered: the run itself failed.
    pub(super) unanswered: usize,
    /// The decision stopped being one this project's map holds between the reading and the write.
    /// Expected to be zero today (approved decisions cannot be retired mid-run); counted so the
    /// buckets still add up.
    pub(super) vanished: usize,
    /// Stale, and the cap stopped the run before reaching them. See [`MAX_TRIAGE_BATCH`].
    pub(super) left_over: usize,
    /// In scope and skipped because git would not say what their anchor code is.
    ///
    /// Skipped rather than triaged: a judgement recorded under the `git-failed` digest would die
    /// when git recovers and have to be bought again. Existing judgements read stale during the
    /// outage and are untouched. A project with no repository
    /// ([`crate::map::stamp::Anchors::NoRepository`]) is triaged normally, as is a decision no
    /// module names (`Computed("")`).
    pub(super) unreadable_anchors: usize,
}

/// Which files one decision's code is, as the owner says it.
#[derive(Deserialize)]
pub(super) struct MapAnchorBody {
    pub(super) decision_id: i64,
    /// Repository-relative, forward slashes. An empty list is legal and is an assertion (the
    /// code was removed), not a no-op.
    pub(super) paths: Vec<String>,
}

/// Write down which files one decision's code is.
///
/// The one act in this map that gives an anchor a memory; everything else is recomputed from the
/// working tree, so deleting a `§` comment would otherwise silently drop the association.
///
/// Every path is resolved inside the project through [`crate::inspect::resolved_within`] (as `cat`
/// and `grep` do), refusing absolute paths, `..` and junctions pointing out of the tree. A path
/// that does not exist or is not a file is refused too. Not restricted to files the map can
/// parse ([`crate::map::scanned`]): `map::stamp::digest` watches any tracked path.
///
/// `204` when a row was written, `404` when the decision is not this project's, not approved, or
/// retired (one answer, as in [`crate::map::store::decide`]).
pub(super) async fn post_project_map_anchors(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<MapAnchorBody>,
) -> Result<StatusCode, StatusCode> {
    let root = resolve_read_root(&state, &id, None).await?;

    let asked = body.paths.clone();
    let checked = tokio::task::spawn_blocking(move || {
        let mut kept: Vec<String> = Vec::with_capacity(asked.len());
        for path in &asked {
            // The map spells paths with forward slashes; a record written otherwise never matches.
            let cleaned = path.trim().replace('\\', "/");
            if cleaned.is_empty() {
                return None;
            }
            let resolved = crate::inspect::resolved_within(&root, &cleaned).ok()?;
            // A directory would be a permanent `gone`: `git ls-files` never answers for it.
            if !resolved.is_file() {
                return None;
            }
            kept.push(cleaned);
        }
        Some(kept)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;

    match crate::map::store::record_anchor(
        &state.pool,
        &id,
        body.decision_id,
        &checked,
        crate::map::store::AnchorSource::Owner,
    )
    .await
    {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(
                %error,
                project_id = %id,
                decision = body.decision_id,
                files = checked.len(),
                "writing down a decision's anchor files failed"
            );
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Ask a model which of the decisions nobody has stamped deserve their owner's eyes.
///
/// Only [`crate::map::stamp::Standing::Never`] decisions: a stamped or lapsed one already has the
/// owner's answer, and a model must not second-guess it. Only rows whose judgement is stale or
/// absent, so a repeat press over an unchanged repository spends nothing. The anchor material is
/// [`project_junction`] and [`anchor_digests`], the same as `GET /map`.
///
/// A failure on one decision never abandons the rest: each is counted and logged, and the route
/// returns the report rather than `502` because rows were already written. A decision git would
/// not answer for is skipped (see [`TriageReport::unreadable_anchors`]).
///
/// No panel built on this may offer a dismiss button: the way out of a flag is a partial stamp
/// with a note.
///
/// `200` with the report. Refusals: `422` for an unknown brain, `404` for a missing project or
/// folder, `503` for `local` with no local model (never a fall back to cloud), `500` for the
/// daemon's own read/write failure.
pub(super) async fn post_project_map_triage(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<MapTriageBody>,
) -> Result<Json<TriageReport>, StatusCode> {
    let brain = read_brain(&body.brain).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let root = resolve_read_root(&state, &id, None).await?;
    let (_, mut junction) = project_junction(&state, &id, root.clone()).await?;
    let (readings, _) = anchor_digests(&root, &junction.decisions).await;

    // The order decides which decisions get a model call under the `MAX_TRIAGE_BATCH` cap. The
    // window is discarded here; `GET /map` returns it.
    let walked = crate::map::recency::walk(&root).await;
    let _ = crate::map::recency::order(&mut junction.decisions, &walked);

    let stamped = crate::map::store::stamps(&state.pool, &id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "project map stamps failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let latest: std::collections::BTreeMap<i64, &crate::map::store::Stamp> = stamped
        .iter()
        .map(|stamp| (stamp.decision_id, stamp))
        .collect();
    // Read once, before any call; this run's own writes cannot change the answer.
    let answered = crate::map::store::judgements(&state.pool, &id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading the triage pile failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let known: std::collections::BTreeMap<i64, &crate::map::store::Judged> = answered
        .iter()
        .map(|judged| (judged.decision_id, judged))
        .collect();

    // Declared here because `Extractor::Loopback` borrows it past the `match`.
    let local_model;
    let (asked, model) = match brain {
        crate::chats::Brain::Cloud => (
            crate::map::intent::Extractor::Cli(state.runner.as_ref()),
            // The brain, not a model name: the CLI picks its own model and
            // `CommandRunner::model_for_stage` answers `None` for an unnamed stage.
            brain.as_str().to_owned(),
        ),
        // Unreachable (`read_brain` yields only `cloud` or `local`) and refused, not given a
        // placeholder: unlike `map/extract` this route writes the answer into the triage pile,
        // and a row recorded against the wrong brain would be a silent lie. There is no hosted
        // extractor in `map::intent::Extractor` to reach for.
        crate::chats::Brain::OpenRouter => {
            tracing::warn!(
                project_id = %id,
                "the hosted brain was asked to triage, which this route has no extractor for"
            );
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        crate::chats::Brain::Local => {
            // Read per request so a changed model name needs no restart.
            let Some(model) = models_config().local_triage_model else {
                tracing::warn!(
                    project_id = %id,
                    "the local brain was asked to triage and this machine has no local model \
                     configured"
                );
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            };
            local_model = model;
            (
                crate::map::intent::Extractor::Loopback {
                    client: &state.web.http,
                    base_url: crate::execution::runner::OLLAMA_BASE_URL,
                    model: &local_model,
                },
                // The model is known here, so the pile names what answered.
                local_model.clone(),
            )
        }
    };

    // One clock for the whole run, so no decision is both in and out of scope mid-sweep.
    let now = chrono::Utc::now();
    let mut report = TriageReport::default();
    let mut attempted = 0usize;

    // Recency order, sorted above; the cap decides which decisions are reached.
    for anchored in &junction.decisions {
        let current = anchor_reading(&readings, anchored.decision_id);
        let standing = crate::map::stamp::standing(
            latest.get(&anchored.decision_id).copied(),
            crate::map::stamp::Anchoring {
                current,
                named: anchored.modules.len(),
                declared: anchored.anchor == crate::map::join::Anchor::Declared,
            },
            now,
        );
        if !matches!(standing, crate::map::stamp::Standing::Never) {
            continue;
        }
        report.in_scope += 1;

        // Must precede the staleness test: during an outage `is_current` calls every stored
        // judgement stale, so every decision would look newly in need of a model.
        if matches!(current, crate::map::stamp::Anchors::Failed) {
            report.unreadable_anchors += 1;
            continue;
        }

        let evidence = crate::map::triage::Evidence {
            decision: anchored,
            anchors: current,
        };
        let digest = crate::map::triage::inputs_digest(evidence);
        if known
            .get(&anchored.decision_id)
            .is_some_and(|judged| crate::map::triage::is_current(&judged.inputs_digest, &digest))
        {
            report.already_current += 1;
            continue;
        }

        // The cap counts attempts, not rows, so unreadable answers still end the run.
        if attempted >= MAX_TRIAGE_BATCH {
            report.left_over += 1;
            continue;
        }
        attempted += 1;

        let said = match crate::map::triage::ask(asked, evidence).await {
            Ok(said) => said,
            Err(error) => {
                tracing::warn!(
                    %error,
                    project_id = %id,
                    decision = anchored.decision_id,
                    brain = %brain.as_str(),
                    "a triage run failed, so nobody looked at this decision"
                );
                report.unanswered += 1;
                continue;
            }
        };
        // An unreadable answer becomes a `flagged` row that says so; with no row the decision
        // would consume a [`MAX_TRIAGE_BATCH`] slot on every run and starve the queue. See
        // [`crate::map::triage::unreadable_flag`].
        let (answer, readable) = match crate::map::triage::parse_answer(&said) {
            Ok(answer) => (answer, true),
            Err(why) => {
                // What the model said goes into the log and the row, so the failure is visible.
                tracing::warn!(
                    project_id = %id,
                    decision = anchored.decision_id,
                    brain = %brain.as_str(),
                    "the triager answered something that is not a judgement: {why}"
                );
                (crate::map::triage::unreadable_flag(&why, &said), false)
            }
        };

        let wrote = crate::map::store::triage(
            &state.pool,
            &id,
            anchored.decision_id,
            answer.judgement,
            &answer.reason,
            &model,
            &digest,
        )
        .await
        .map_err(|error| {
            // The table refusing the row is a handler bug (`parse_answer` already refuses what the
            // CHECK would), so stop rather than count it.
            tracing::warn!(
                %error,
                project_id = %id,
                decision = anchored.decision_id,
                "recording a judgement failed"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        if !wrote {
            report.vanished += 1;
        } else if readable {
            report.judged += 1;
        } else {
            report.unreadable += 1;
        }
    }

    Ok(Json(report))
}

/// The project's layers: the frozen baseline judged against the tree as it is now, with the
/// owner's moves on top. The first read freezes the baseline.
pub(super) async fn project_layers(
    state: &AppState,
    id: &str,
    structure: &crate::map::Structure,
) -> Result<crate::map::layers::Layering, StatusCode> {
    let fail = |error: sqlx::Error| {
        tracing::warn!(%error, project_id = %id, "reading the project's layers failed");
        StatusCode::INTERNAL_SERVER_ERROR
    };
    let paths: Vec<String> = structure.modules.iter().map(|m| m.path.clone()).collect();
    let mut baseline = crate::map::store::layer_baseline(&state.pool, id)
        .await
        .map_err(fail)?;
    if baseline.layers.is_empty() && !paths.is_empty() {
        let derived = crate::map::layers::assign(
            &paths,
            &structure.imports,
            &std::collections::BTreeMap::new(),
        );
        // A concurrent first read can win the freeze and make this one fail (SQLITE_BUSY); that
        // is not an error, the baseline is read back below either way.
        if let Err(error) =
            crate::map::store::freeze_layers(&state.pool, id, &derived, &structure.imports).await
        {
            tracing::warn!(%error, project_id = %id, "freezing the project's layers failed; re-reading the baseline");
        }
        // Read it back: a concurrent first read may have frozen before this one did.
        baseline = crate::map::store::layer_baseline(&state.pool, id)
            .await
            .map_err(fail)?;
    }
    let overrides = crate::map::store::layer_overrides(&state.pool, id)
        .await
        .map_err(fail)?;
    Ok(crate::map::layers::layering(
        &paths,
        &structure.imports,
        &baseline,
        &overrides,
    ))
}

/// Which module the owner moves, and where. `null` or absent takes the move back.
#[derive(Deserialize)]
pub(super) struct MapLayerBody {
    pub(super) path: String,
    pub(super) layer: Option<u32>,
}

/// `POST /projects/{id}/map/layers`: `204` when the move (or its removal) was written, `422` for
/// a path outside the project or not a file, or a layer past the ceiling, `404` for an unknown
/// project.
pub(super) async fn post_project_map_layer(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<MapLayerBody>,
) -> Result<StatusCode, StatusCode> {
    let root = resolve_read_root(&state, &id, None).await?;

    if body
        .layer
        .is_some_and(|layer| layer > crate::map::layers::MAX_LAYER)
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let cleaned = body.path.trim().replace('\\', "/");
    if cleaned.is_empty() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let checked = {
        let cleaned = cleaned.clone();
        tokio::task::spawn_blocking(move || {
            crate::inspect::resolved_within(&root, &cleaned)
                .map(|resolved| resolved.is_file())
                .unwrap_or(false)
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    };
    if !checked {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }

    crate::map::store::set_layer_override(&state.pool, &id, &cleaned, body.layer)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "writing a layer override failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /projects/{id}/map/layers/baseline`: the owner accepts today's graph. The layers are
/// derived again from the tree as it is now and replace the frozen baseline, so every import that
/// was `new` becomes part of it. The owner's own moves stay: they are decisions, not a portrait.
/// `204` when written, `404` for an unknown project.
pub(super) async fn post_project_map_layer_baseline(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let root = resolve_read_root(&state, &id, None).await?;
    let structure = tokio::task::spawn_blocking(move || crate::map::structure(&root))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                return StatusCode::NOT_FOUND;
            }
            tracing::warn!(%error, project_id = %id, "reading the tree to re-freeze layers failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    let paths: Vec<String> = structure.modules.iter().map(|m| m.path.clone()).collect();
    let derived = crate::map::layers::assign(
        &paths,
        &structure.imports,
        &std::collections::BTreeMap::new(),
    );
    crate::map::store::refreeze_layers(&state.pool, &id, &derived, &structure.imports)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "re-freezing the project's layers failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(StatusCode::NO_CONTENT)
}
