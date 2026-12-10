//! Delegation `Desk`, `Rejoin`, mismatch reconciliation, lineage lookup, and recovery.

use super::*;

#[derive(Clone)]
pub(super) struct Expected {
    binding: Binding,
    baseline: i64,
    created: i64,
    starting: bool,
}

pub(crate) struct Desk {
    pub(super) reservations: watch::Sender<BTreeMap<String, Expected>>,
    pub(super) roster: watch::Sender<BTreeMap<String, (Option<String>, String)>>,
    pub(super) fleet: std::sync::Weak<std::sync::mpsc::Sender<super::super::Ask>>,
}

#[derive(Clone)]
pub(crate) struct Rejoin {
    reservations: watch::Receiver<BTreeMap<String, Expected>>,
    roster: watch::Receiver<BTreeMap<String, (Option<String>, String)>>,
    fleet: std::sync::Weak<std::sync::mpsc::Sender<super::super::Ask>>,
}

/// Reconciliation is asynchronous. A discrepancy cannot grant authority or
/// hold up the principal’s ordinary work while the fleet repairs its index.
pub(in crate::fleet) struct Mismatch {
    principal: String,
    binding: Binding,
    state: MismatchState,
}
impl Mismatch {
    pub(in crate::fleet) fn id(&self) -> &str {
        &self.binding.delegation_id
    }
}
enum MismatchState {
    Missing,
    Stopped(String, i64),
    Inconsistent(String),
}

pub(crate) struct ActiveListener {
    pub id: String,
    pub principal: String,
    pub delegate: String,
    pub baseline: i64,
    pub created: i64,
}

impl Rejoin {
    pub(crate) fn has_principal(&self, id: &str) -> bool {
        self.reservations.borrow().contains_key(id)
    }
    pub(crate) fn any(&self) -> bool {
        !self.reservations.borrow().is_empty()
    }
    pub(crate) fn has_active_listeners(&self) -> bool {
        self.reservations.borrow().values().any(|e| !e.starting)
    }
    pub(crate) fn listeners(&mut self) -> Vec<ActiveListener> {
        self.reservations
            .borrow_and_update()
            .iter()
            .filter(|(_, e)| !e.starting)
            .map(|(principal, e)| ActiveListener {
                id: e.binding.delegation_id.clone(),
                principal: principal.clone(),
                delegate: e.binding.delegate_agent_id.clone(),
                baseline: e.baseline,
                created: e.created,
            })
            .collect()
    }
    pub(crate) async fn wait_for_change(&mut self) -> bool {
        self.reservations.changed().await.is_ok()
    }

    pub(crate) fn reconcile(&self, actor: &mut clarp_actor::Actor, now: i64) {
        let principal = actor.profile().agent_id.clone();
        let expected = self.reservations.borrow().get(&principal).cloned();
        let notify = |binding: Binding, state: MismatchState| {
            if let Some(tx) = self.fleet.upgrade() {
                let _ = tx.send(super::super::Ask::DelegationMismatch(Mismatch {
                    principal: principal.clone(),
                    binding,
                    state,
                }));
            }
        };
        if let Some(active) = actor.active_delegation().cloned()
            && expected.as_ref().map(|row| &row.binding) != Some(&active)
        {
            let why = "delegation reservation missing".to_string();
            let state = match actor.close_unreserved(&active, &why, now) {
                Ok(()) => MismatchState::Stopped(why, now),
                Err(error) => MismatchState::Inconsistent(error.to_string()),
            };
            notify(active, state);
        }
        let Some(expect) = expected else { return };
        if actor.active_delegation() == Some(&expect.binding) || expect.starting {
            return;
        }
        let state = match actor.recorded_delegation(&expect.binding.delegation_id) {
            Ok(Some((Transition::Stop { binding, reason }, at))) if binding == expect.binding => {
                MismatchState::Stopped(reason, at)
            }
            Ok(None) => MismatchState::Missing,
            Ok(Some(_)) => MismatchState::Inconsistent(
                "delegation history disagrees with current log binding".into(),
            ),
            Err(e) => MismatchState::Inconsistent(e.to_string()),
        };
        notify(expect.binding, state);
    }

    pub(crate) fn descends_from(&self, agent: &str, ancestor: &str) -> bool {
        let roster = self.roster.borrow();
        let mut id = agent;
        let mut seen = std::collections::HashSet::new();
        while !id.is_empty() && seen.insert(id) {
            if id == ancestor {
                return true;
            }
            id = roster.get(id).and_then(|(p, _)| p.as_deref()).unwrap_or("");
        }
        false
    }
    pub(crate) fn backend(&self, id: &str) -> Option<String> {
        self.roster.borrow().get(id).map(|(_, b)| b.clone())
    }
}

impl Desk {
    pub(in crate::fleet) fn open(
        works: &super::super::Works,
        store: &mut dyn KeyValue,
        tx: &Arc<std::sync::mpsc::Sender<super::super::Ask>>,
    ) -> Result<Self, String> {
        let mut skipped = 0;
        let expected = recover(
            store,
            &works.config.data_dir,
            |principal| {
                works
                    .engine
                    .open(
                        &works.config.data_dir.join("agents").join(principal),
                        works.codecs.clone(),
                    )
                    .map_err(|e| e.to_string())
            },
            |id, why| {
                skipped += 1;
                works
                    .log
                    .line(&format!("clarp-host: delegation {id} skipped: {why}"));
            },
        )?;
        if skipped > 0 {
            works.log.line(&format!(
                "clarp-host: {skipped} reservations could not be reconciled"
            ));
        }
        Ok(Self {
            reservations: watch::channel(expected).0,
            roster: watch::channel(BTreeMap::new()).0,
            fleet: Arc::downgrade(tx),
        })
    }
    pub(in crate::fleet) fn for_worker(&self) -> Rejoin {
        Rejoin {
            reservations: self.reservations.subscribe(),
            roster: self.roster.subscribe(),
            fleet: self.fleet.clone(),
        }
    }
    pub(in crate::fleet) fn known_record(&self, r: &AgentRecord) {
        self.roster.send_modify(|known| {
            known.insert(
                r.agent_id.clone(),
                (r.parent_agent_id.clone(), r.backend.clone()),
            );
        });
    }
    pub(super) fn expects(&self, row: &Reservation) -> bool {
        self.reservations
            .borrow()
            .get(&row.principal_agent_id)
            .is_some_and(|entry| entry.binding == row.binding())
    }
    pub(super) fn expect(&self, row: &Reservation, starting: bool) {
        self.reservations.send_modify(|map| {
            map.insert(
                row.principal_agent_id.clone(),
                Expected {
                    binding: row.binding(),
                    baseline: row.message_through,
                    created: row.created_at,
                    starting,
                },
            );
        });
    }
    pub(super) fn forget(&self, row: &Reservation) {
        self.reservations.send_modify(|map| {
            if map
                .get(&row.principal_agent_id)
                .is_some_and(|e| e.binding == row.binding())
            {
                map.remove(&row.principal_agent_id);
            }
        });
    }
}
impl Fleet {
    pub(in crate::fleet) fn reconcile_mismatch(&mut self, m: Mismatch) -> Result<(), String> {
        if !self
            .delegation_desk
            .reservations
            .borrow()
            .get(&m.principal)
            .is_some_and(|e| e.binding == m.binding)
        {
            // A reservation omitted during startup must stay untouched, even if
            // the actor subsequently succeeds in closing its orphan START.
            return match m.state {
                MismatchState::Inconsistent(why) => Err(why),
                _ => Ok(()),
            };
        }
        let Some(row) = find(self.store.as_ref(), &m.binding.delegation_id)? else {
            return Ok(());
        };
        if row.principal_agent_id != m.principal || row.binding() != m.binding {
            return Err("delegation reconciliation identity mismatch".into());
        }
        if row.stopped_at.is_none() {
            match m.state {
                MismatchState::Inconsistent(why) => return Err(why),
                MismatchState::Missing => {
                    self.remove_abandoned_credential(&row.delegation_id)?;
                    row.abandon(self.store.as_mut())?;
                }
                MismatchState::Stopped(reason, at) => {
                    let mut writes = vec![];
                    row.stopped(self.store.as_ref(), at, &reason, &mut writes)?;
                    self.store
                        .put_together(&writes)
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        self.delegation_desk.forget(&row);
        Ok(())
    }
}

impl Fleet {
    pub(super) fn current_for(&self, principal: &str) -> Result<Option<Reservation>, ApiError> {
        let Some(expected) = self
            .delegation_desk
            .reservations
            .borrow()
            .get(principal)
            .cloned()
        else {
            return Ok(None);
        };
        let actor = self.delegation_member(principal).map_err(unavailable)?;
        let state = actor.agent.delegation(DelegationCommand::Inspect(None))?;
        if state.active.as_ref() != Some(&expected.binding) {
            return Ok(None);
        }
        let row = find(self.store.as_ref(), &expected.binding.delegation_id)
            .map_err(unavailable)?
            .ok_or_else(|| unavailable("missing delegation reservation"))?;
        Ok(Some(row))
    }
    pub(in crate::fleet) fn has_delegated_ancestor(&self, start: &str) -> Result<bool, ApiError> {
        let mut key = match self.delegation_member(start) {
            Ok(member) => member.record.agent_id.clone(),
            Err(_) => return Ok(false),
        };
        let mut seen = std::collections::HashSet::new();
        while seen.insert(key.clone()) {
            let principal = self
                .delegation_desk
                .reservations
                .borrow()
                .iter()
                .find(|(_, e)| e.binding.delegate_agent_id == key)
                .map(|(p, _)| p.clone());
            if let Some(principal) = principal
                && self.current_for(&principal)?.is_some()
            {
                return Ok(true);
            }
            let Some(parent) = self.stored_agent(&key)?.and_then(|r| r.parent_agent_id) else {
                break;
            };
            key = parent;
        }
        Ok(false)
    }
}

pub(crate) async fn lineage(
    app: &crate::edge::App,
    claimed: &str,
    token: Option<&str>,
) -> Result<(), ApiError> {
    let caller = match token {
        Some(token) => crate::turn_identity::caller(app, token)
            .await?
            .map(|m| m.record.agent_id.clone()),
        None => None,
    };
    for name in caller
        .as_deref()
        .into_iter()
        .chain((!claimed.is_empty()).then_some(claimed))
    {
        if app
            .fleet
            .goal_delegation(Request::Descendant(name.into()))
            .await?
            == true
        {
            return Err(conflict(
                "a bookkeeping delegate does not start helpers or forks",
            ));
        }
    }
    Ok(())
}

pub(super) fn remove_credential(root: &Path, id: &str) -> Result<(), String> {
    // Only Host-issued credential names can address the private file.
    if id.len() != 18 || !id.starts_with("dg") || !id[2..].bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid delegation id in reservation".into());
    }
    match fs::remove_file(root.join("delegations").join(format!("{id}.token"))) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

pub(super) fn recover(
    store: &mut dyn KeyValue,
    root: &Path,
    mut open_log: impl FnMut(&str) -> Result<Box<dyn clarp_ports::log::AgentLog>, String>,
    mut skipped: impl FnMut(&str, &str),
) -> Result<BTreeMap<String, Expected>, String> {
    let mut expected = BTreeMap::new();
    for (principal, bytes) in store.list(PRINCIPALS).map_err(|e| e.to_string())? {
        let id = match std::str::from_utf8(&bytes) {
            Ok(id) => id,
            Err(_) => {
                let label = format!(
                    "invalid delegation ID (hex {:02x?}) for {principal}",
                    &bytes[..bytes.len().min(32)]
                );
                skipped(&label, "non-UTF-8 reservation");
                continue;
            }
        };
        let result = (|| -> Result<Option<Expected>, String> {
            let row = find(store, id)?.ok_or("missing principal reservation")?;
            if row.principal_agent_id != principal || row.delegation_id != id {
                return Err("misplaced principal reservation".into());
            }
            if store
                .get(DELEGATES, &row.delegate_agent_id)
                .map_err(|e| e.to_string())?
                .as_deref()
                != Some(id.as_bytes())
            {
                return Err("missing or mismatched delegate role key".into());
            }
            let log = open_log(&principal)?;
            match clarp_actor::delegation::recorded(log.as_ref(), id).map_err(|e| e.to_string())? {
                None => {
                    remove_credential(root, id)?;
                    row.abandon(store)?;
                    Ok(None)
                }
                Some((Transition::Stop { binding, reason }, at)) if binding == row.binding() => {
                    let mut writes = vec![];
                    row.stopped(store, at, &reason, &mut writes)?;
                    store.put_together(&writes).map_err(|e| e.to_string())?;
                    Ok(None)
                }
                Some((Transition::Start { binding }, _))
                    if binding == row.binding()
                        && row.stopped_at.is_none()
                        && clarp_actor::delegation::active(log.as_ref())
                            .map_err(|e| e.to_string())?
                            .as_ref()
                            == Some(&binding) =>
                {
                    Ok(Some(Expected {
                        binding,
                        baseline: row.message_through,
                        created: row.created_at,
                        starting: false,
                    }))
                }
                Some(_) => Err("delegation reservation disagrees with its log".into()),
            }
        })();
        match result {
            Ok(Some(entry)) => {
                expected.insert(principal, entry);
            }
            Ok(None) => {}
            Err(why) => skipped(id, &why),
        }
    }
    Ok(expected)
}

