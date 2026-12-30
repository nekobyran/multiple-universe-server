//! One-use, short-lived game login verification codes.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Extension, Path as UrlPath, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use ring::digest::{SHA256, digest};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::admin::{AdminState, internal, now_seconds};
use crate::admin_api::{PageQuery, blocking, forbidden, page, parse_id, store_error};
use crate::admin_auth::Actor;
use crate::admin_store::{self as store, StoreError};

const LOGIN_CODE_TTL_SECONDS: i64 = 5 * 60;
const LOGIN_CODE_DIGITS: usize = 10;

pub(super) fn ensure_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS login_codes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            code_digest TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL,
            created_by TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            used_at INTEGER,
            revoked_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS login_codes_active
            ON login_codes (expires_at)
            WHERE used_at IS NULL AND revoked_at IS NULL;",
    )
}

pub(super) fn router() -> Router<Arc<AdminState>> {
    Router::new()
        .route("/admin/login-codes", get(list).post(issue))
        .route("/admin/login-codes/{id}", delete(revoke))
}

fn table_exists(connection: &Connection) -> rusqlite::Result<bool> {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'login_codes'",
            [],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
}

fn open_database(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

fn normalized_code(code: &str) -> Option<&str> {
    let code = code.trim();
    (code.len() == LOGIN_CODE_DIGITS && code.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(code)
}

fn digest_code(code: &str) -> String {
    let digest = digest(&SHA256, code.as_bytes());
    let mut encoded = String::with_capacity(64);
    for byte in digest.as_ref() {
        encoded.push_str(&format!("{byte:02x}"));
    }
    encoded
}

fn generate_code() -> Result<String, getrandom::Error> {
    const SPACE: u64 = 10_000_000_000;
    const LIMIT: u64 = u64::MAX - (u64::MAX % SPACE);
    loop {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes)?;
        let value = u64::from_le_bytes(bytes);
        if value < LIMIT {
            return Ok(format!("{:010}", value % SPACE));
        }
    }
}

/// Whether any unused, unrevoked, unexpired login code exists.
///
/// A database that predates the login-code table has no active code.
pub(crate) fn has_active(path: &Path) -> rusqlite::Result<bool> {
    let connection = open_database(path)?;
    if !table_exists(&connection)? {
        return Ok(false);
    }
    connection
        .query_row(
            "SELECT EXISTS(
            SELECT 1 FROM login_codes
             WHERE used_at IS NULL AND revoked_at IS NULL AND expires_at > ?1
        )",
            params![now_seconds()],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
}

/// Atomically redeem one login code. A code can succeed at most once.
pub(crate) fn consume(path: &Path, code: &str) -> rusqlite::Result<bool> {
    let Some(code) = normalized_code(code) else {
        return Ok(false);
    };
    let connection = open_database(path)?;
    if !table_exists(&connection)? {
        return Ok(false);
    }
    let changed = connection.execute(
        "UPDATE login_codes SET used_at = ?1
          WHERE code_digest = ?2
            AND used_at IS NULL
            AND revoked_at IS NULL
            AND expires_at > ?1",
        params![now_seconds(), digest_code(code)],
    )?;
    Ok(changed == 1)
}

async fn list(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("login codes"));
    }
    let (offset, limit) = page(query)?;
    let items = blocking(move || {
        state.with_admin(|connection| -> Result<_, StoreError> {
            let mut statement = connection.prepare(
                "SELECT id, expires_at, created_at, used_at, revoked_at
                 FROM login_codes ORDER BY id DESC LIMIT ?1 OFFSET ?2",
            )?;
            let rows = statement.query_map(params![limit, offset], |row| {
                Ok(json!({
                    "id": row.get::<_, i64>(0)?,
                    "expires_at": row.get::<_, i64>(1)?,
                    "created_at": row.get::<_, i64>(2)?,
                    "used_at": row.get::<_, Option<i64>>(3)?,
                    "revoked_at": row.get::<_, Option<i64>>(4)?,
                }))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    })
    .await?
    .map_err(store_error)?;
    Ok(Json(json!({"items": items})))
}

async fn issue(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
) -> Result<Response, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("login codes"));
    }
    let code = generate_code().map_err(|_| internal())?;
    let digest = digest_code(&code);
    let now = now_seconds();
    let expires_at = now + LOGIN_CODE_TTL_SECONDS;
    let id = blocking(move || {
        state.with_admin(|connection| -> Result<_, StoreError> {
            let transaction = connection.transaction()?;
            transaction.execute(
                "INSERT INTO login_codes (code_digest, created_at, created_by, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![digest, now, actor.name, expires_at],
            )?;
            let id = transaction.last_insert_rowid();
            store::audit(
                &transaction,
                &actor.name,
                actor.role.as_str(),
                "login_code.issue",
                &format!("login_code:{id}"),
                &json!({}),
                now,
            )?;
            transaction.commit()?;
            Ok(id)
        })
    })
    .await?
    .map_err(store_error)?;
    let mut response =
        Json(json!({"id": id, "code": code, "expires_at": expires_at})).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store".parse().map_err(|_| internal())?,
    );
    Ok(response)
}

async fn revoke(
    State(state): State<Arc<AdminState>>,
    Extension(actor): Extension<Actor>,
    UrlPath(raw_id): UrlPath<String>,
) -> Result<Json<Value>, Response> {
    if !actor.role.can_manage_content() {
        return Err(forbidden("login codes"));
    }
    let id = parse_id(&raw_id)?;
    let now = now_seconds();
    blocking(move || {
        state.with_admin(|connection| -> Result<_, StoreError> {
            let transaction = connection.transaction()?;
            let changed = transaction.execute(
                "UPDATE login_codes SET revoked_at = ?1
                  WHERE id = ?2 AND used_at IS NULL AND revoked_at IS NULL",
                params![now, id],
            )?;
            if changed == 0 {
                return Err(StoreError::NotFound);
            }
            store::audit(
                &transaction,
                &actor.name,
                actor.role.as_str(),
                "login_code.revoke",
                &format!("login_code:{id}"),
                &json!({}),
                now,
            )?;
            transaction.commit()?;
            Ok(())
        })
    })
    .await?
    .map_err(store_error)?;
    Ok(Json(json!({"ok": true, "revoked": true})))
}


