//! `GET /backups/archive/{kind}/{id}`: one archived run (`runs`) or tree job (`trees`) with its
//! dependent rows, read from the archive file next to the database. Built by
//! `crate::archive::read`. Owner-only: it sits under the `backups` prefix, which `auth.rs`
//! reserves for the owner.

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/backups/archive/{kind}/{id}", get(get_archived))
}

fn error(status: StatusCode, message: String) -> axum::response::Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

async fn get_archived(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
) -> impl IntoResponse {
    let Some(kind) = crate::archive::read::kind_named(&kind) else {
        return error(
            StatusCode::NOT_FOUND,
            format!("unknown archive kind {kind}"),
        );
    };
    let db_file = state.pool.connect_options().get_filename().to_owned();
    let Some(archive) = crate::archive::archive_path_for(&db_file) else {
        return error(StatusCode::NOT_FOUND, "no archive".to_owned());
    };
    match crate::archive::read::fetch(&archive, kind, &id).await {
        Ok(Some(record)) => Json(record).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, format!("{id} is not archived")),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}
