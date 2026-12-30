//! Loopback HTTP endpoints and the small on-device page for `.wxsave` files.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Extension, Path as UrlPath, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Router, body::Bytes};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::json;

use crate::admin::{AdminState, error, internal};
use crate::admin_api::{blocking, parse_id};
use crate::admin_auth::Actor;
use crate::save_archive::{self, MAX_COMPRESSED_BYTES, SaveArchiveError};

fn with_admin<R>(
    state: &AdminState,
    run: impl FnOnce(&mut Connection) -> Result<R, SaveArchiveError>,
) -> Result<R, SaveArchiveError> {
    let mut connection = Connection::open(&state.db_path).map_err(SaveArchiveError::Storage)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(SaveArchiveError::Storage)?;
    crate::admin_store::ensure_schema(&connection).map_err(|error| match error {
        crate::admin_store::StoreError::Storage(source) => SaveArchiveError::Storage(source),
        _ => SaveArchiveError::Invalid("archive_admin_schema"),
    })?;
    run(&mut connection)
}

pub(crate) fn router() -> Router<Arc<AdminState>> {
    Router::new()
        .route("/players/{id}/archive", get(export_archive))
        .route("/players/{id}/archive/inspect", post(inspect_archive))
        .route("/players/{id}/archive/import", post(import_archive))
        .route(
            "/players/{id}/archive/undo",
            get(undo_info).post(undo_import),
        )
}

pub(crate) async fn page() -> Html<&'static str> {
    Html(include_str!("save_archive_page.html"))
}

pub(crate) async fn script() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("save_archive_page.js"),
    )
        .into_response()
}

fn require_restore(actor: &Actor) -> Result<(), Response> {
    if actor.role.can_delete_players() {
        Ok(())
    } else {
        Err(crate::admin_api::forbidden("full-save restore"))
    }
}

fn archive_error(failure: SaveArchiveError) -> Response {
    match failure {
        SaveArchiveError::NotFound => error(
            StatusCode::NOT_FOUND,
            "player_not_found",
            "player not found",
        ),
        SaveArchiveError::Invalid(reason) => error(
            StatusCode::BAD_REQUEST,
            reason,
            "full-save archive was rejected",
        ),
        SaveArchiveError::Conflict(reason) => error(
            StatusCode::CONFLICT,
            reason,
            "full-save archive conflicts with another account",
        ),
        SaveArchiveError::Corrupt => error(
            StatusCode::BAD_REQUEST,
            "archive_corrupt",
            "full-save compression stream is corrupt",
        ),
        SaveArchiveError::TargetMismatch => error(
            StatusCode::CONFLICT,
            "archive_player_mismatch",
            "archive belongs to a different player",
        ),
        SaveArchiveError::RollbackMissing => error(
            StatusCode::NOT_FOUND,
            "rollback_missing",
            "no verified rollback archive is available",
        ),
        SaveArchiveError::Io
        | SaveArchiveError::Storage(_)
        | SaveArchiveError::Audit
        | SaveArchiveError::VerifyMismatch => internal(),
    }
}

async fn read_limited(request: Request) -> Result<Bytes, Response> {
    to_bytes(request.into_body(), MAX_COMPRESSED_BYTES + 1)
        .await
        .map_err(|_| {
            error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "archive_too_large",
                "full-save archive exceeds 16 MiB",
            )
        })
}

async fn export_archive(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath(raw_id): UrlPath<String>,
) -> Result<Response, Response> {
    require_restore(&actor)?;
    let id = parse_id(&raw_id)?;
    let now = crate::admin::now_seconds();
    let bytes = blocking(move || -> Result<_, SaveArchiveError> {
        with_admin(&state, |connection| {
            save_archive::export_bytes(connection, id, now)
        })
    })
    .await?
    .map_err(archive_error)?;
    let filename = format!("player-{id}.wxsave");
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|_| internal())?;
    let mut response = Body::from(bytes).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/gzip"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    Ok(response)
}

async fn inspect_archive(
    State(_state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath(raw_id): UrlPath<String>,
    request: Request,
) -> Result<Json<serde_json::Value>, Response> {
    require_restore(&actor)?;
    let target = parse_id(&raw_id)?;
    let body = read_limited(request).await?;
    let archive = blocking(move || save_archive::verify_bytes(&body))
        .await?
        .map_err(archive_error)?;
    let summary = archive.summary();
    Ok(Json(json!({
        "matches_target": summary.player_id == target,
        "target_player_id": target,
        "archive": summary,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmQuery {
    confirmed: Option<String>,
}

fn confirmed(query: &ConfirmQuery) -> bool {
    matches!(query.confirmed.as_deref(), Some("1" | "true"))
}

async fn import_archive(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath(raw_id): UrlPath<String>,
    Query(query): Query<ConfirmQuery>,
    request: Request,
) -> Result<Json<serde_json::Value>, Response> {
    require_restore(&actor)?;
    if !confirmed(&query) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "confirmation_required",
            "import requires explicit confirmation",
        ));
    }
    let target = parse_id(&raw_id)?;
    let body = read_limited(request).await?;
    let actor_name = actor.name.clone();
    let role = actor.role.as_str();
    let now = crate::admin::now_seconds();
    let root = save_archive::rollback_root(&state.db_path);
    let result = blocking(move || -> Result<_, SaveArchiveError> {
        with_admin(&state, |connection| {
            save_archive::apply_bytes(connection, target, &body, &root, &actor_name, role, now)
        })
    })
    .await?
    .map_err(archive_error)?;
    Ok(Json(json!({
        "ok": true,
        "player_id": result.player_id,
        "rollback_file": result.rollback_file,
        "archive": result.summary,
    })))
}

async fn undo_info(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath(raw_id): UrlPath<String>,
) -> Result<Json<serde_json::Value>, Response> {
    require_restore(&actor)?;
    let id = parse_id(&raw_id)?;
    let root = save_archive::rollback_root(&state.db_path);
    let info = blocking(move || save_archive::latest_rollback_info(&root, id))
        .await?
        .map_err(archive_error)?;
    Ok(Json(json!({
        "available": info.is_some(),
        "rollback": info,
    })))
}

async fn undo_import(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath(raw_id): UrlPath<String>,
    Query(query): Query<ConfirmQuery>,
) -> Result<Json<serde_json::Value>, Response> {
    require_restore(&actor)?;
    if !confirmed(&query) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "confirmation_required",
            "undo requires explicit confirmation",
        ));
    }
    let id = parse_id(&raw_id)?;
    let actor_name = actor.name.clone();
    let role = actor.role.as_str();
    let now = crate::admin::now_seconds();
    let root = save_archive::rollback_root(&state.db_path);
    let result = blocking(move || -> Result<_, SaveArchiveError> {
        with_admin(&state, |connection| {
            save_archive::undo_latest(connection, id, &root, &actor_name, role, now)
        })
    })
    .await?
    .map_err(archive_error)?;
    Ok(Json(json!({
        "ok": true,
        "player_id": result.player_id,
        "restored_file": result.restored_file,
        "archive": result.summary,
    })))
}
