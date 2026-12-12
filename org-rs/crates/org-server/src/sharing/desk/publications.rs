//! The store mutex and read transaction are already held. After authenticating
//! the requester, restrict the connection itself to the selected publications
//! until the rows are materialized. The guard is dropped before the transaction.
use org_core::{sha256_hex, ApiError};
use org_desk::Publication;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::Connection;

struct PublishedOnly<'a>(&'a Connection);

impl<'a> PublishedOnly<'a> {
    fn enter(conn: &'a Connection) -> Self {
        conn.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Select if event.accessor.is_none() => Authorization::Allow,
            AuthAction::Read {
                table_name: "desk_publications",
                column_name: "desk_id" | "artifact_id" | "sha256" | "title" | "content",
            } if event.database_name == Some("main") && event.accessor.is_none() => {
                Authorization::Allow
            }
            _ => Authorization::Deny,
        }));
        Self(conn)
    }
}

impl Drop for PublishedOnly<'_> {
    fn drop(&mut self) {
        self.0
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    }
}

pub(super) fn read(conn: &Connection, desk: &str) -> Result<Vec<Publication>, ApiError> {
    let _restriction = PublishedOnly::enter(conn);
    let mut stmt = conn.prepare(
        "SELECT artifact_id,sha256,title,content FROM main.desk_publications
         WHERE desk_id=?1 ORDER BY artifact_id",
    )?;
    let mut rows = stmt.query([desk])?;
    let mut articles = Vec::new();
    while let Some(row) = rows.next()? {
        let article = Publication {
            artifact_id: row.get(0)?,
            sha256: row.get(1)?,
            title: row.get(2)?,
            content: row.get(3)?,
        };
        if sha256_hex(article.content.as_bytes()) != article.sha256 {
            return Err(ApiError::conflict(
                "publication_changed",
                "approved publication changed",
            ));
        }
        articles.push(article);
    }
    Ok(articles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_database_denies_private_tables_functions_and_writes_during_retrieval() {
        let state = org_core::AppState::new_in_memory("test").unwrap();
        state
            .db
            .with_conn(|db| {
                let forbidden = [
                    "SELECT content FROM artifacts",
                    "SELECT transcript_json FROM shared_agents",
                    "SELECT body FROM agent_turns",
                    "SELECT body FROM room_messages",
                    "SELECT content FROM skills",
                    "SELECT question FROM desk_approvals",
                    "SELECT email FROM users",
                    "SELECT token_hash FROM tokens",
                    "SELECT random()",
                    "DELETE FROM desk_publications",
                    "UPDATE desk_publications SET title='changed'",
                    "INSERT INTO users DEFAULT VALUES",
                    "ATTACH DATABASE ':memory:' AS alternate",
                    "PRAGMA query_only=OFF",
                ];
                for sql in forbidden {
                    assert!(db.prepare(sql).is_ok(), "{sql}");
                }
                {
                    let _guard = PublishedOnly::enter(db);
                    assert!(db
                        .prepare("SELECT content FROM main.desk_publications WHERE desk_id=?1")
                        .is_ok());
                    for sql in forbidden {
                        assert!(db.prepare(sql).is_err(), "{sql}");
                    }
                }
                for sql in forbidden {
                    assert!(db.prepare(sql).is_ok(), "{sql}");
                }
                Ok(())
            })
            .unwrap();
    }
}
