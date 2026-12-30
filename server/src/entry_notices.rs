//! Read-only login announcements. Never expose administration or reward fields.
use crate::server_rules::Rules;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn read(path: &Path) -> rusqlite::Result<Value> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    public_snapshot(&db)
}

fn public_snapshot(db: &Connection) -> rusqlite::Result<Value> {
    let rules = Rules::read(db)?;
    let mut notices = Vec::new();
    if db.table_exists(None, "admin_notices")? {
        let mut query = db.prepare(
            "SELECT id, title, body_markdown, COALESCE(published_at, updated_at)
             FROM admin_notices WHERE status = 'published' AND kind IN ('marquee', 'emergency')
             ORDER BY COALESCE(published_at, updated_at) DESC, id DESC LIMIT 20",
        )?;
        let rows = query.query_map([], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "title": row.get::<_, String>(1)?,
                "content": row.get::<_, String>(2)?,
                "published": row.get::<_, i64>(3)?
            }))
        })?;
        for row in rows {
            notices.push(row?);
        }
    }
    Ok(json!({
        "ok": true,
        "maintenance": rules.maintenance_mode,
        "message": if rules.maintenance_mode { rules.maintenance_message } else { String::new() },
        "motd": rules.motd,
        "notices": notices
    }))
}


