use super::*;
use crate::store::audit;
use std::collections::HashSet;

fn yes() -> bool {
    true
}
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub read_only_tools: Vec<String>,
    #[serde(default = "yes")]
    pub require_approval_for_writes: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Apply {
    connectors: Vec<Config>,
    #[serde(default)]
    prune: bool,
}
pub fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
impl Config {
    fn validate(&mut self, net: net::Network) -> Result<()> {
        if self.name.is_empty() {
            self.name.clone_from(&self.id);
        }
        let url = net.url(&self.url)?;
        if url.query().is_some()
            || !valid_id(&self.id)
            || self.id == "apply"
            || self.name.len() > 256
            || self.name.chars().any(char::is_control)
            || self.scopes.iter().any(|s| {
                s.is_empty() || !s.bytes().all(|c| matches!(c,0x21|0x23..=0x5b|0x5d..=0x7e))
            })
            || self.read_only_tools.iter().any(|s| !valid_id(s))
            || self
                .client_id
                .as_ref()
                .is_some_and(|s| s.is_empty() || s.chars().any(char::is_control))
        {
            return Err(Error::Invalid);
        }
        self.url = if url.path() == "/" && !self.url.ends_with('/') {
            url.origin().ascii_serialization()
        } else {
            url.into()
        };
        Ok(())
    }
}
pub fn load(db: &Connection, id: &str) -> Result<(Config, String)> {
    let (text, revision): (String, String) = db
        .query_row(
            "SELECT config,revision FROM connector_catalog WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(Error::Missing)?;
    Ok((serde_json::from_str(&text)?, revision))
}
fn ids(db: &Connection) -> Result<Vec<String>> {
    let mut stmt = db.prepare("SELECT id FROM connector_catalog ORDER BY id")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
fn remove(db: &Connection, actor: &str, id: &str) -> Result<()> {
    db.execute("DELETE FROM connector_pending WHERE id=?", [id])?;
    db.execute("DELETE FROM connector_grants WHERE id=?", [id])?;
    if db.execute("DELETE FROM connector_catalog WHERE id=?", [id])? != 0 {
        audit(db, actor, id, "removed")?;
    }
    Ok(())
}
fn save(db: &Connection, principal: &Identity, c: &Config) -> Result<()> {
    let actor = principal.user.as_str();
    match load(db, &c.id) {
        Ok((old, _)) => {
            if old == *c {
                return Ok(());
            }
            // A signed turn may provision connectors, but may not grant
            // itself unguarded access using an existing user's consent.
            let weaker = old.require_approval_for_writes
                && (!c.require_approval_for_writes
                    || c.read_only_tools
                        .iter()
                        .any(|t| !old.read_only_tools.contains(t)));
            if principal.agent.is_some()
                && weaker
                && db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM connector_grants WHERE id=?)",
                    [&c.id],
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Err(Error::Forbidden);
            }
            if old.url != c.url || old.scopes != c.scopes || old.client_id != c.client_id {
                remove(db, actor, &c.id)?;
            }
            db.execute("DELETE FROM connector_approvals WHERE server_id=?", [&c.id])?;
            db.execute("DELETE FROM connector_pending WHERE id=?", [&c.id])?;
        }
        Err(Error::Missing) => (),
        Err(e) => return Err(e),
    }
    db.execute(
        "INSERT OR REPLACE INTO connector_catalog VALUES(?,?,?)",
        (&c.id, serde_json::to_string(c)?, random()?),
    )?;
    audit(db, actor, &c.id, "configured")
}
impl Broker {
    fn status(&self, db: &Connection, who: &str, id: &str) -> Result<Value> {
        let (config, _) = load(db, id)?;
        let mut row = serde_json::to_value(config)?;
        row["connected"] = json!(false);
        row["tools"] = json!([]);
        row["granted_scopes"] = json!([]);
        row["expires_at"] = Value::Null;
        match self.grant(db, who, id) {
            Ok((g, _, _)) => {
                let tools: String = db.query_row(
                    "SELECT tools FROM connector_grants WHERE who=? AND id=?",
                    (who, id),
                    |r| r.get(0),
                )?;
                row["tools"] = serde_json::from_str(&tools)?;
                row["connected"] = json!(g.usable());
                row["expires_at"] = json!(g.expires);
                row["granted_scopes"] = json!(g.scopes);
            }
            Err(Error::Reconnect) => (),
            Err(e) => return Err(e),
        }
        Ok(row)
    }
    pub fn catalog(
        &self,
        actor: &impl Access,
        method: &str,
        id: &str,
        action: &str,
        body: Value,
    ) -> Result<Value> {
        self.authorized(actor, |db, p| self.change(db, p, method, id, action, body))
    }

    fn change(
        &self,
        db: &Connection,
        p: &Identity,
        method: &str,
        id: &str,
        action: &str,
        body: Value,
    ) -> Result<Value> {
        let who = p.user.as_str();
        match (method, id, action) {
            ("GET", "", "") => {
                let rows = ids(db)?
                    .iter()
                    .map(|s| self.status(db, who, s))
                    .collect::<Result<Vec<_>>>()?;
                return Ok(json!({"connectors":rows,"can_manage":p.manage}));
            }
            ("GET", _, "") => return self.status(db, who, id),
            ("GET", _, "audit") => {
                let mut stmt = db.prepare(
                    "SELECT at,event FROM connector_audit
                     WHERE who=? AND id=? ORDER BY seq DESC LIMIT 500",
                )?;
                let rows = stmt.query_map((who, id), |r| {
                    Ok(json!({"at":r.get::<_,i64>(0)?,"event":r.get::<_,String>(1)?}))
                })?;
                return Ok(json!({"events":rows.collect::<rusqlite::Result<Vec<_>>>()?}));
            }
            ("POST", _, "disconnect") => {
                db.execute(
                    "DELETE FROM connector_pending WHERE who=? AND id=?",
                    (who, id),
                )?;
                if db.execute(
                    "DELETE FROM connector_grants WHERE who=? AND id=?",
                    (who, id),
                )? != 0
                {
                    audit(db, who, id, "disconnected")?;
                }
            }
            _ if !p.manage => return Err(Error::Forbidden),
            ("POST", "apply", "") => {
                let apply: Apply = serde_json::from_value(body).map_err(|_| Error::Invalid)?;
                let mut seen = HashSet::new();
                for mut item in apply.connectors {
                    if !seen.insert(item.id.clone()) {
                        return Err(Error::Invalid);
                    }
                    item.validate(self.net)?;
                    save(db, p, &item)?;
                }
                if apply.prune {
                    for key in ids(db)? {
                        if !seen.contains(&key) {
                            remove(db, who, &key)?;
                        }
                    }
                }
            }
            ("PUT", _, "") => {
                let mut item: Config = serde_json::from_value(body).map_err(|_| Error::Invalid)?;
                if item.id != id {
                    return Err(Error::Invalid);
                }
                item.validate(self.net)?;
                save(db, p, &item)?;
            }
            ("POST", _, "policy") => {
                let (mut item, _) = load(db, id)?;
                item.require_approval_for_writes = body["require_approval_for_writes"]
                    .as_bool()
                    .ok_or(Error::Invalid)?;
                save(db, p, &item)?;
            }
            ("DELETE", _, "") => remove(db, who, id)?,
            _ => return Err(Error::Invalid),
        }
        Ok(json!({"ok":true}))
    }
}
