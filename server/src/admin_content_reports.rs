//! Report administration on the server's existing database connection.

use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Extension, Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::admin::{AdminState, error, json_rejection, now_seconds};
use crate::admin_api::{
    blocking, ensure_penalty_target, forbidden, parse_id, penalty_json, penalty_target_error,
    store_error, PenaltyTargetError,
};
use crate::admin_auth::Actor;
use crate::admin_store::{self as store, StoreError};

pub(super) fn router() -> Router<Arc<AdminState>> {
    Router::new()
        .route("/reports", get(reports).post(create_report))
        .route("/reports/{id}", get(report_detail).patch(update_report))
        .route("/reports/{id}/penalty", post(report_penalty))
        .route("/reports/{id}/penalty/{penalty_id}", delete(revoke_report_penalty))
}

fn report_json(report: &store::Report) -> Value {
    json!({
        "id": report.id,
        "player_id": report.player_id.to_string(),
        "player_name": report.player_name,
        "reporter_player_id": report.reporter_player_id.map(|id| id.to_string()),
        "category": report.category,
        "content": report.content,
        "evidence": report.evidence,
        "status": report.status,
        "resolution": report.resolution,
        "handled_by": report.handled_by,
        "created_at": report.created_at,
        "updated_at": report.updated_at,
        "total_for_player": report.total_for_player,
    })
}

fn report_json_with_penalty(
    connection: &rusqlite::Connection,
    report: &store::Report,
    now: i64,
) -> Result<Value, StoreError> {
    let mut result = report_json(report);
    if report.status != "resolved" {
        return Ok(result);
    }
    let mut statement = connection.prepare(
        "SELECT detail FROM admin_audit WHERE action='report.penalty' AND target=?1 ORDER BY id DESC",
    )?;
    let details = statement.query_map([format!("report:{}", report.id)], |row| row.get::<_, String>(0))?;
    let mut ids = Vec::new();
    for detail in details {
        let value: Value = serde_json::from_str(&detail?)
            .map_err(|_| StoreError::Invalid("report audit"))?;
        let penalty_id = value.get("penalty_id").and_then(Value::as_i64)
            .ok_or(StoreError::Invalid("report penalty"))?;
        if !ids.contains(&penalty_id) {
            ids.push(penalty_id);
        }
    }
    drop(statement);
    if !ids.is_empty() {
        let penalties = store::list_penalties(connection, report.player_id, now)?;
        result["penalties"] = Value::Array(ids.into_iter().map(|id| {
            penalties.iter().find(|penalty| penalty.id == id)
                .map_or_else(|| json!({"id":id, "missing":true}), |penalty| penalty_json(penalty, now))
        }).collect());
    }
    Ok(result)
}

#[derive(Deserialize)]
struct StatusQuery {
    status: Option<String>,
    offset: Option<u32>,
    limit: Option<u32>,
}

async fn reports(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    query: Result<Query<StatusQuery>, QueryRejection>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_moderate_players() {
        return Err(forbidden("reports"));
    }
    let Query(query) =
        query.map_err(|_| error(StatusCode::BAD_REQUEST, "bad_request", "invalid query"))?;
    let limit = query.limit.unwrap_or(50);
    let offset = query.offset.unwrap_or(0);
    if limit == 0 || limit > crate::admin_api::MAX_PAGE {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "limit must be 1..=200",
        ));
    }
    let status = query.status;
    let now = now_seconds();
    let (items, total) = blocking(move || {
        state.with_admin(|connection| -> Result<_, StoreError> {
            let (reports, total) = store::list_reports(connection, status.as_deref(), offset, limit)?;
            let items = reports.iter()
                .map(|report| report_json_with_penalty(connection, report, now))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((items, total))
        })
    })
    .await?
    .map_err(store_error)?;
    Ok(Json(json!({
        "items": items,
        "total": total,
        "statuses": store::REPORT_STATUSES,
    })))
}

async fn report_detail(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath(raw_id): UrlPath<String>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_moderate_players() {
        return Err(forbidden("reports"));
    }
    let id = parse_id(&raw_id)?;
    let report = blocking(move || state.with_admin(|connection| {
        let report = store::report(connection, id)?;
        report_json_with_penalty(connection, &report, now_seconds())
    }))
        .await?
        .map_err(store_error)?;
    Ok(Json(report))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateReportBody {
    player_id: String,
    category: String,
    content: String,
    evidence: Option<Value>,
    reporter_player_id: Option<String>,
}

async fn create_report(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    body: Result<Json<CreateReportBody>, JsonRejection>,
) -> Result<Response, Response> {
    if !actor.role.can_moderate_players() {
        return Err(forbidden("reports"));
    }
    let Json(body) = body.map_err(json_rejection)?;
    let player_id = parse_id(&body.player_id)?;
    let reporter = match body.reporter_player_id.as_deref() {
        Some(raw) => Some(parse_id(raw)?),
        None => None,
    };
    let name = actor.name;
    let role = actor.role;
    let report = blocking(move || {
        state.with_admin(|connection| -> Result<_, StoreError> {
            let transaction = connection.transaction()?;
            let report = store::create_report(
                &transaction,
                player_id,
                reporter,
                &body.category,
                &body.content,
                body.evidence.as_ref().unwrap_or(&Value::Null),
                now_seconds(),
            )?;
            store::audit(
                &transaction,
                &name,
                role.as_str(),
                "report.create",
                &format!("report:{}", report.id),
                &json!({ "player_id": player_id, "category": report.category }),
                now_seconds(),
            )?;
            transaction.commit()?;
            Ok(report)
        })
    })
    .await?
    .map_err(store_error)?;
    Ok((StatusCode::CREATED, Json(report_json(&report))).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateReportBody {
    status: String,
    resolution: Option<String>,
}

async fn update_report(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath(raw_id): UrlPath<String>,
    body: Result<Json<UpdateReportBody>, JsonRejection>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_moderate_players() {
        return Err(forbidden("reports"));
    }
    let Json(body) = body.map_err(json_rejection)?;
    let id = parse_id(&raw_id)?;
    let name = actor.name;
    let role = actor.role;
    let report = blocking(move || {
        state.with_admin(|connection| -> Result<_, StoreError> {
            let transaction = connection.transaction()?;
            let report = store::set_report_status(
                &transaction,
                id,
                &body.status,
                body.resolution.as_deref(),
                &name,
                now_seconds(),
            )?;
            store::audit(
                &transaction,
                &name,
                role.as_str(),
                "report.status",
                &format!("report:{id}"),
                &json!({ "status": report.status }),
                now_seconds(),
            )?;
            transaction.commit()?;
            Ok(report)
        })
    })
    .await?
    .map_err(store_error)?;
    Ok(Json(report_json(&report)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportPenaltyBody {
    kind: String,
    scope: String,
    target_value: Option<String>,
    reason: Option<String>,
    duration_seconds: Option<i64>,
}

/// Commit the penalty, report transition and audit record together.
async fn report_penalty(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath(raw_id): UrlPath<String>,
    body: Result<Json<ReportPenaltyBody>, JsonRejection>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_moderate_players() {
        return Err(forbidden("reports"));
    }
    let Json(body) = body.map_err(json_rejection)?;
    let id = parse_id(&raw_id)?;
    let now = now_seconds();
    let expires_at = match body.duration_seconds {
        Some(seconds) if seconds <= 0 => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "duration_seconds must be positive or omitted",
            ));
        }
        Some(seconds) => Some(now.checked_add(seconds).ok_or_else(|| {
            error(StatusCode::BAD_REQUEST, "bad_request", "duration_seconds is too large")
        })?),
        None => None,
    };
    let (penalty, report) = blocking(move || {
        state.with_admin(|connection| -> Result<_, PenaltyTargetError> {
            let transaction = connection.transaction()?;
            let report = store::report(&transaction, id)?;
            ensure_penalty_target(&transaction, &actor, report.player_id)?;
            let target_value = crate::admin_api::penalty_destination(
                &body.kind, &body.scope, body.target_value.as_deref(), report.player_id,
            )?;
            let penalty = store::create_penalty(
                &transaction,
                Some(report.player_id),
                &body.kind,
                &body.scope,
                target_value.as_deref(),
                body.reason.as_deref().unwrap_or(&report.content),
                &actor.name,
                now,
                expires_at,
            )?;
            let resolution = format!("处罚 {}/{}", penalty.kind, penalty.scope);
            let report = store::set_report_status(
                &transaction,
                id,
                "resolved",
                Some(&resolution),
                &actor.name,
                now,
            )?;
            store::audit(
                &transaction,
                &actor.name,
                actor.role.as_str(),
                "report.penalty",
                &format!("report:{id}"),
                &json!({ "penalty_id": penalty.id, "kind": penalty.kind, "scope": penalty.scope }),
                now,
            )?;
            transaction.commit()?;
            Ok((penalty, report))
        })
    })
    .await?
    .map_err(penalty_target_error)?;
    Ok(Json(json!({
        "penalty": penalty_json(&penalty, now),
        "report": report_json(&report),
    })))
}

/// Revoke only a penalty recorded by this report's moderation transaction.
async fn revoke_report_penalty(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath((raw_id, raw_penalty_id)): UrlPath<(String, String)>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_moderate_players() {
        return Err(forbidden("reports"));
    }
    let id = parse_id(&raw_id)?;
    let penalty_id = parse_id(&raw_penalty_id)?;
    let now = now_seconds();
    let name = actor.name;
    let role = actor.role;
    let report = blocking(move || {
        state.with_admin(|connection| -> Result<_, StoreError> {
            let transaction = connection.transaction()?;
            let current = store::report(&transaction, id)?;
            let linked = {
                let mut statement = transaction.prepare(
                    "SELECT detail FROM admin_audit WHERE action='report.penalty' AND target=?1",
                )?;
                let rows = statement.query_map([format!("report:{id}")], |row| row.get::<_, String>(0))?;
                let mut linked = false;
                for detail in rows {
                    let value: Value = serde_json::from_str(&detail?)
                        .map_err(|_| StoreError::Invalid("report audit"))?;
                    if value.get("penalty_id").and_then(Value::as_i64) == Some(penalty_id) {
                        linked = true;
                        break;
                    }
                }
                linked
            };
            if !linked || current.status != "resolved" {
                return Err(StoreError::NotFound);
            }
            store::revoke_penalty(&transaction, penalty_id, now)?;
            let resolution = format!("处罚 #{penalty_id} 已撤销");
            let report = store::set_report_status(
                &transaction, id, "resolved", Some(&resolution), &name, now,
            )?;
            store::audit(
                &transaction, &name, role.as_str(), "report.penalty_revoke",
                &format!("report:{id}"), &json!({"penalty_id":penalty_id}), now,
            )?;
            transaction.commit()?;
            Ok(report)
        })
    }).await?.map_err(store_error)?;
    Ok(Json(json!({"ok":true, "report":report_json(&report)})))
}


