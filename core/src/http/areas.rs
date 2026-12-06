//! Areas (`/areas`, `/agents/{id}/area`). Owner routes: in no `auth.rs` table, so default-deny
//! leaves them to Control/Admin, like `/knowledge`.

use axum::routing::put;

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/areas", get(list_areas_route).post(create_area_route))
        .route("/areas/{slug}", get(get_area_route))
        .route("/agents/{id}/area", put(put_agent_area))
}

async fn list_areas_route(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::area::views::AreaSummary>>, StatusCode> {
    crate::area::views::summaries(&state.pool)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "listing areas failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[derive(Deserialize)]
struct CreateAreaBody {
    name: String,
}

/// The owner makes an area by name. The slug is the normalised name; a name with no usable
/// slug is refused with 422. An area that already exists answers 200, a new one 201.
async fn create_area_route(
    State(state): State<AppState>,
    Json(body): Json<CreateAreaBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), StatusCode> {
    let Some(slug) = crate::area::normalise_slug(&body.name) else {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    };
    let display_name = body.name.trim().to_owned();
    // Uncancellable: the area row and its first study are one act. A client disconnect between the
    // insert and the enqueue would otherwise leave an area that never gets studied.
    uncancellable(async move {
        let created = {
            let mut connection = state.pool.acquire().await.map_err(|error| {
                tracing::warn!(%error, "creating an area failed");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
            crate::area::ensure_area_in(&mut connection, &slug, &display_name)
                .await
                .map_err(|error| {
                    tracing::warn!(%slug, %error, "creating an area failed");
                    StatusCode::INTERNAL_SERVER_ERROR
                })?
            // The connection drops here, before the enqueue takes its own.
        };
        let status = if created {
            // Best effort: the area exists either way.
            if let Err(error) =
                crate::area::study::enqueue_study(&state.pool, &slug, "new_area").await
            {
                tracing::warn!(%error, area = %slug, "could not queue the first study of a new area");
            }
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        Ok((status, Json(serde_json::json!({ "slug": slug }))))
    })
    .await?
}

async fn get_area_route(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> Result<Json<crate::area::views::AreaDetail>, StatusCode> {
    match crate::area::views::detail(&state.pool, &slug).await {
        Ok(Some(found)) => Ok(Json(found)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%slug, %error, "reading area failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[derive(Deserialize)]
struct AreaBody {
    area: Option<String>,
}

async fn put_agent_area(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<AreaBody>,
) -> StatusCode {
    match crate::area::set_agent_area(&state.pool, &id, body.area.as_deref()).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(crate::area::SetAreaError::NoSuchAgent) => StatusCode::NOT_FOUND,
        Err(crate::area::SetAreaError::NoSuchArea) => StatusCode::UNPROCESSABLE_ENTITY,
        Err(crate::area::SetAreaError::Db(error)) => {
            tracing::warn!(agent_id = %id, %error, "setting the agent's area failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    async fn post_area(state: &AppState, name: &str) -> StatusCode {
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/areas")
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(Body::from(serde_json::json!({ "name": name }).to_string()))
            .unwrap();
        build_router(state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status()
    }

    async fn queued(state: &AppState, slug: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM area_study_queue WHERE area = ? AND reason = 'new_area'",
        )
        .bind(slug)
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_new_area_queues_one_first_study_and_an_existing_one_queues_none() {
        let state = super::super::tests::test_state().await;
        assert_eq!(post_area(&state, "Data Science").await, StatusCode::CREATED);
        assert_eq!(queued(&state, "data-science").await, 1);
        assert_eq!(post_area(&state, "Data Science").await, StatusCode::OK);
        assert_eq!(queued(&state, "data-science").await, 1);
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_study_queue")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(total, 1);
    }
}
