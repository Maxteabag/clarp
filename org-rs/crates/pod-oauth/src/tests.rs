use super::*;

struct Actor(&'static str, bool);
impl Access for Actor {
    fn identify(&self, _: &Connection) -> Result<Identity> {
        Ok(Identity {
            origin: "personal".into(),
            user: self.0.into(),
            manage: self.1,
            org: true,
            agent: None,
        })
    }
}

#[test]
fn sealed_credentials_are_unique_and_bound_to_record_owner_and_kind() -> Result<()> {
    let key = store::Key::open(None)?;
    let secret = "synthetic-refresh-credential";
    let mut sealed = key.seal("a", "one", "grant", &secret)?;
    assert_ne!(sealed, key.seal("a", "one", "grant", &secret)?);
    assert!(!sealed.windows(secret.len()).any(|w| w == secret.as_bytes()));
    for (user, id, kind) in [
        ("b", "one", "grant"),
        ("a", "two", "grant"),
        ("a", "one", "pending"),
    ] {
        assert!(key.open_record::<String>(user, id, kind, &sealed).is_err());
    }
    assert_eq!(
        key.open_record::<String>("a", "one", "grant", &sealed)?,
        secret
    );
    sealed[0] ^= 1;
    assert!(key
        .open_record::<String>("a", "one", "grant", &sealed)
        .is_err());
    Ok(())
}

#[test]
fn offboard_is_atomic_with_the_callers_transaction() -> Result<()> {
    let broker = Broker::new(
        Arc::new(Mutex::new(Connection::open_in_memory()?)),
        None,
        false,
    )?;
    let add = |db: &Connection| {
        for user in ["a", "b"] {
            for id in ["one", "two"] {
                db.execute(
                    "INSERT INTO connector_grants(who,id,secret,login) VALUES(?,?,x'01','login')",
                    (user, id),
                )?;
                db.execute(
                    "INSERT INTO connector_pending VALUES(?,?,'state',x'02',123)",
                    (user, id),
                )?;
            }
        }
        Ok(())
    };
    broker.write(add)?;
    let counts = |db: &Connection| {
        Ok(db.query_row(
            "SELECT
         (SELECT count(*) FROM connector_grants WHERE who='a'),
         (SELECT count(*) FROM connector_pending WHERE who='a'),
         (SELECT count(*) FROM connector_revocations WHERE who='a'),
         (SELECT count(*) FROM connector_grants WHERE who='b')",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )?)
    };
    let rolled: Result<()> = broker.write(|db| {
        assert_eq!(offboard(db, "a")?, 2);
        Err(Error::Conflict)
    });
    assert!(rolled.is_err());
    assert_eq!(broker.write(counts)?, (2, 2, 0, 2));
    broker.write(|db| Ok(offboard(db, "a")?))?;
    assert_eq!(broker.write(counts)?, (0, 0, 2, 2));
    Ok(())
}

#[test]
fn repeated_apply_does_not_invalidate_an_existing_login_or_pending_decision() -> Result<()> {
    let broker = Broker::new(
        Arc::new(Mutex::new(Connection::open_in_memory()?)),
        None,
        false,
    )?;
    let admin = Actor("a", true);
    let member = Actor("b", false);
    let spec = json!({"connectors":[{"id":"one","url":"https://resource.example/mcp"}]});
    let apply = |actor: &Actor| broker.catalog(actor, "POST", "apply", "", spec.clone());
    assert!(matches!(apply(&member), Err(Error::Forbidden)));
    apply(&admin)?;
    let revision = broker.write(|db| {
        db.execute(
            "INSERT INTO connector_grants(who,id,secret,login) VALUES('b','one',x'01','login')",
            [],
        )?;
        db.execute(
            "INSERT INTO connector_approvals(
            id,server_id,tool_name,arguments_json,requested_by_user_id,agent_id,
            status,expires_at,created_at,binding)
            VALUES('key','one','write','{}','b','agent','pending',0,0,'digest')",
            [],
        )?;
        Ok(load(db, "one")?.1)
    })?;
    apply(&admin)?;
    broker.write(|db| {
        let (config, current) = load(db, "one")?;
        assert_eq!(revision, current);
        assert!(config.require_approval_for_writes);
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM connector_grants
            WHERE who='b' AND login='login')",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM connector_approvals
            WHERE id='key' AND status='pending')",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        Ok(())
    })?;
    Ok(())
}

#[tokio::test]
async fn metadata_transport_rejects_nonpublic_endpoints_without_dialing() {
    let net = net::Network(false);
    for url in [
        "http://example.org",
        "https://127.0.0.1",
        "https://[::1]",
        "https://[::ffff:127.0.0.1]",
        "https://10.0.0.1",
        "https://169.254.169.254",
        "https://100.64.0.1",
        "https://a:b@example.org",
        "file:///tmp",
    ] {
        assert!(matches!(net.client(url).await, Err(Error::Invalid)));
    }
}

#[test]
fn a_missing_or_replaced_key_cannot_silently_reset_the_outbox() -> Result<()> {
    let dir = std::env::temp_dir().join(random()?);
    std::fs::create_dir(&dir)?;
    let key = dir.join("connector.key");
    let db = dir.join("connectors.sqlite");
    drop(Broker::personal(&dir, false)?);
    let original = std::fs::read(&key)?;
    Broker::verify_restore(&dir, &db)?;
    std::fs::remove_file(&key)?;
    assert!(Broker::personal(&dir, false).is_err());
    assert!(!key.exists());
    let _other = store::Key::open(Some(&dir))?;
    assert!(Broker::verify_restore(&dir, &db).is_err());
    assert!(Broker::personal(&dir, false).is_err());
    std::fs::write(&key, original)?;
    drop(Broker::personal(&dir, false)?);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
