//! Council and teams (`/council/*`, `/teams/*`, `/team-*`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        // The teams pillar, all owner-only except `/team-files/read`, the only route a team run's
        // own key opens; the key, never the body, decides which folder it reads (see
        // `team::post_read_file`). `auth::TEAM_ROUTES` enforces the split.
        .route(
            "/teams",
            get(crate::team::list_teams).post(crate::team::create_team),
        )
        .route(
            "/teams/{id}",
            get(crate::team::get_team)
                .put(crate::team::update_team)
                .delete(crate::team::delete_team),
        )
        .route("/teams/{id}/runs", post(crate::team::post_team_run))
        .route("/team-runs", get(crate::team::list_team_runs))
        .route(
            "/team-runs/{id}",
            get(crate::team::get_team_run).delete(crate::team::delete_team_run),
        )
        .route(
            "/team-runs/{id}/cancel",
            post(crate::team::post_team_run_cancel),
        )
        .route(
            "/team-runs/{id}/actions",
            get(crate::team::list_team_run_actions),
        )
        .route("/team-files/read", post(crate::team::post_read_file))
        // `/team-pressure`, not `/teams/pressure`: a static segment there would shadow `/teams/{id}`
        // for a team named `pressure`.
        .route("/team-pressure", get(get_team_pressure))
        // A department POSTs what it would like done; only the owner reads the queue.
        // `auth::TEAM_ROUTES` lists the POST and not the GET.
        .route(
            "/team-actions",
            post(crate::team::post_team_action).get(crate::team::list_open_actions),
        )
        .route("/team-recruits", post(crate::team::post_team_recruit))
        // POST only, no GET twin: a member may leave words for a colleague but not read the
        // department's mail. What each node is told is chosen by the daemon in its prompt.
        .route("/team-notes", post(crate::team::post_team_note))
        // POST only: a department may speak into the owner's chat but must not READ it.
        .route("/team-reports", post(crate::team::post_team_report))
        // All Control, and NONE in `auth::TEAM_ROUTES`: a department neither arms nor fires a rule,
        // which stops a chain feeding itself beneath the graph the cycle check walks.
        .route(
            "/team-triggers",
            get(crate::team::list_triggers).post(crate::team::create_trigger),
        )
        .route(
            "/team-triggers/{id}",
            axum::routing::delete(crate::team::delete_trigger),
        )
        .route(
            "/team-triggers/{id}/enable",
            post(crate::team::post_trigger_enable),
        )
        .route(
            "/team-triggers/{id}/next",
            get(crate::team::get_trigger_next),
        )
        // The council. In no scope table in `auth.rs` (Admin and the control token only): its POST
        // spends money across up to nine model invocations.
        .route(
            "/council",
            get(crate::council::list_councils).post(crate::council::post_council),
        )
        // The form's defaults. A static segment, so the router prefers it over `{id}`.
        .route("/council/config", get(crate::council::get_council_config))
        .route("/council/{id}", get(crate::council::get_council))
        .route(
            "/council/{id}/cancel",
            post(crate::council::post_council_cancel),
        )
}

#[derive(Deserialize)]
pub(super) struct PressureQuery {
    /// The team, by name. Resolves to its most recent job.
    pub(super) team: Option<String>,
    /// Or one specific job, by `team_runs.id`. Wins over the name when both are given.
    pub(super) job: Option<String>,
}

/// How much window each agent of the team cost, per round.
///
/// `protected`, not public: it names agents, rounds and how much context each spent.
///
/// Neither parameter has a default: guessing a team would answer about the wrong team.
pub(super) async fn get_team_pressure(
    State(state): State<AppState>,
    Query(query): Query<PressureQuery>,
) -> Result<Json<crate::pressure::Report>, StatusCode> {
    let scope = match (query.job, query.team) {
        (Some(job), _) => crate::pressure::Scope::Job(job),
        (None, Some(team)) => crate::pressure::Scope::Team(team),
        (None, None) => return Err(StatusCode::BAD_REQUEST),
    };
    match crate::pressure::measure(&state.pool, scope).await {
        Ok(report) => Ok(Json(report)),
        // A misspelt name and a team that never ran differ: this is the first; the other answers
        // 200 with `never_ran`.
        Err(sqlx::Error::RowNotFound) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}
