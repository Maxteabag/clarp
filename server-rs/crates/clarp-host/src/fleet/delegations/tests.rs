use super::*;
use clarp_ports::{kv::KeyValueEngine, log::LogEngine};
use clarp_store_mem::{MemEngine, MemKeyValue};

fn reservation(id: &str, principal: &str, helper: &str) -> Reservation {
    Reservation {
        delegation_id: id.into(),
        principal_agent_id: principal.into(),
        delegate_agent_id: helper.into(),
        token_hash: "fixture".into(),
        created_at: 10,
        created_reason: "fixture".into(),
        message_through: 2,
        stopped_at: None,
        stopped_reason: String::new(),
    }
}

#[test]
fn each_cut_in_the_two_store_protocol_recovers_the_principals_committed_answer() {
    let id = "dg0000000000000001";
    for cut in 1..=4 {
        let root = std::env::temp_dir().join(format!("clarp-books-{}", crate::ids::hex(6)));
        let logs = MemEngine::new();
        let keys = MemKeyValue::new();
        let mut store = keys.open(&root).unwrap();
        let row = reservation(id, "a", "b");
        let log = || {
            logs.open(&root.join("a"), clarp_codec::standard_set("none").unwrap())
                .unwrap()
        };
        let profile = clarp_actor::Profile {
            agent_id: "a".into(),
            session: "one".into(),
            conversation_id: "c".into(),
            dir: root.join("a"),
            run_dir: root.join("run"),
            cwd: root.clone(),
            model: None,
            effort: None,
            told: None,
            tool_env: vec![],
            stop_grace_ms: 1000,
            keep_spools: false,
            accounts: clarp_kernel::recovery::Accounts::None,
            epoch: "test".into(),
            hides_coordination: false,
        };
        let open = || {
            clarp_actor::Actor::open(
                profile.clone(),
                Arc::new(clarp_backend::scripted::Scripted::echo()),
                log(),
                10,
            )
            .unwrap()
            .0
        };
        let mut actor = open();
        row.reserve(store.as_mut()).unwrap();
        let token = root.join("delegations").join(format!("{id}.token"));
        credential(&token, "synthetic").unwrap();
        if cut >= 2 {
            assert!(
                actor
                    .change_delegation(
                        Transition::Start {
                            binding: row.binding()
                        },
                        11
                    )
                    .unwrap()
            );
        }
        if cut >= 3 {
            assert!(
                actor
                    .change_delegation(
                        Transition::Stop {
                            binding: row.binding(),
                            reason: "finished".into()
                        },
                        12
                    )
                    .unwrap()
            );
        }
        if cut == 4 {
            let mut writes = vec![];
            row.stopped(store.as_ref(), 12, "finished", &mut writes)
                .unwrap();
            store.put_together(&writes).unwrap();
        }
        drop(actor);
        drop(store);
        let mut store = keys.open(&root).unwrap();
        let recovered = recover(
            store.as_mut(),
            &root,
            |principal| {
                assert_eq!(principal, "a");
                Ok(log())
            },
            |id, why| panic!("{id}: {why}"),
        )
        .unwrap();
        let actor = open();
        assert_eq!(actor.admits_delegate(id, Some("b")), cut == 2);
        assert_eq!(recovered.contains_key("a"), cut == 2);
        assert_eq!(
            active_for_agent(store.as_ref(), "a").unwrap().len(),
            usize::from(cut == 2)
        );
        assert_eq!(
            active_for_agent(store.as_ref(), "b").unwrap().len(),
            usize::from(cut == 2)
        );
        assert_eq!(token.exists(), cut != 1);
        assert_eq!(find(store.as_ref(), id).unwrap().is_some(), cut != 1);
        for who in ["a", "b"] {
            let history = for_agent(store.as_ref(), who).unwrap();
            assert_eq!(history.len(), usize::from(cut != 1));
            if let Some(r) = history.first() {
                assert_eq!(r.stopped_at, (cut >= 3).then_some(12));
                assert_eq!(r.stopped_reason, if cut >= 3 { "finished" } else { "" });
            }
        }
        if cut == 2 {
            // A worker opening with START but without the matching fleet reservation
            // must stop it before serving a command.
            let desk = Desk {
                reservations: watch::channel(BTreeMap::new()).0,
                roster: watch::channel(BTreeMap::new()).0,
                fleet: std::sync::Weak::new(),
            };
            let mut actor = actor;
            desk.for_worker().reconcile(&mut actor, 15);
            assert!(!actor.admits_delegate(id, Some("b")));
            assert!(
                matches!(actor.delegation_transition(id).unwrap(),Some(Transition::Stop{reason,..}) if reason=="delegation reservation missing")
            );
            drop(actor);
            assert!(!open().admits_delegate(id, Some("b")));
        } else {
            drop(actor);
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn the_fleets_two_active_role_keys_are_independent() {
    let mut store = MemKeyValue::new()
        .open(Path::new("delegation-roles"))
        .unwrap();
    reservation("one", "a", "b")
        .reserve(store.as_mut())
        .unwrap();
    assert!(
        reservation("two", "a", "c")
            .reserve(store.as_mut())
            .is_err()
    );
    assert!(
        reservation("two", "c", "b")
            .reserve(store.as_mut())
            .is_err()
    );
    assert!(find(store.as_ref(), "two").unwrap().is_none());
    reservation("second", "b", "c")
        .reserve(store.as_mut())
        .unwrap();
    assert_eq!(active_for_agent(store.as_ref(), "b").unwrap().len(), 2);
}
