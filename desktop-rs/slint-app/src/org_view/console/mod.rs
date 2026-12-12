//! Privileged organization state is transient. A verified profile opens the
//! console. A new session invalidates the entire model and its in-flight work.
mod actions;
mod rows;

use super::{STATE, set_error};
use crate::{AppWindow, OrgBridge, OrgConsole};
use clarp_core::{
    org_client::{OrgConfig, OrgInviteCreated, console::*},
    tr,
};
use clarp_net::{org::OrgHttpClient, org_console::Failure};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::{Cell, RefCell};

#[derive(Default)]
struct Data {
    members: Vec<Member>,
    invites: Vec<Invitation>,
    budgets: Vec<Budget>,
    usage: Vec<Usage>,
    targets: Vec<Target>,
    pending: Option<Operation>,
    receipt: String,
    task: Option<tokio::task::JoinHandle<()>>,
}

thread_local! {
    static DATA: RefCell<Data> = RefCell::new(Data::default());
    static EPOCH: Cell<u64> = const {Cell::new(0)};
}

pub(super) fn epoch() -> u64 {
    EPOCH.get()
}

pub(super) fn is_tab(tab: &str) -> bool {
    matches!(tab, "members" | "budgets")
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn clear_invite(b: &OrgBridge<'_>, c: &OrgConsole<'_>) {
    b.set_invite_email("".into());
    b.set_invite_name("".into());
    b.set_invite_groups("".into());
    b.set_invite_rooms("".into());
    c.set_invite_index(0);
}

fn hide_receipt(b: &OrgBridge<'_>) {
    b.set_created_invite_code("".into());
    b.set_created_invite_url("".into());
    DATA.with_borrow_mut(|d| d.receipt.clear());
}

pub(super) fn reset(w: &AppWindow) {
    EPOCH.set(epoch().wrapping_add(1));
    super::managed_host::cancel_provision(w);
    crate::connectors::reset_org(w);
    if let Some(task) = DATA.replace(Data::default()).task {
        task.abort();
    }
    let b = w.global::<OrgBridge>();
    let c = w.global::<OrgConsole>();
    c.set_verified_url("".into());
    c.set_loading(false);
    c.set_question("".into());
    c.set_confirm_label("".into());
    c.set_notice("".into());
    c.set_error("".into());
    c.set_role_label("".into());
    c.set_query("".into());
    c.set_people(Default::default());
    c.set_caps(Default::default());
    c.set_total("".into());
    c.set_usage(Default::default());
    c.set_target_index(-1);
    c.set_targets(Default::default());
    c.set_amount("".into());
    c.set_hard(false);
    c.set_roles(Default::default());
    c.set_invite_roles(Default::default());
    clear_invite(&b, &c);
    hide_receipt(&b);
    if is_tab(&b.get_active_tab()) || b.get_active_tab() == "connectors" {
        b.set_active_tab("connect".into());
    }
}

pub(super) fn profile(w: &AppWindow, cfg: &OrgConfig, active: bool) {
    let c = w.global::<OrgConsole>();
    c.set_role_label(rows::role(&cfg.role).into());
    if !active || !cfg.has_session() || !cfg.is_org_admin() || cfg.user_id.is_empty() {
        return;
    }
    let labels: Vec<slint::SharedString> = ROLES.iter().map(|r| rows::role(r).into()).collect();
    c.set_invite_roles(model(labels[..4].to_vec()));
    c.set_roles(if cfg.is_org_owner() {
        model(labels)
    } else {
        c.get_invite_roles()
    });
    c.set_verified_url(cfg.effective_base_url().into());
}

pub(super) fn denied(w: &AppWindow) {
    reset(w);
    super::sync_governance_roles(w, "", &[]);
    let b = w.global::<OrgBridge>();
    b.set_user_role("".into());
    b.set_directory_users(Default::default());
    b.set_status_message("".into());
    set_error(
        w,
        // i18n: Organization, permission error. Check Health on Overview rechecks the current session.
        tr!("Access changed. Check your connection or sign in again."),
    );
}

enum Operation {
    Members,
    Spending,
    Create(Invite),
    Revoke(String),
    Change(String, Change),
    Offboard(String),
    Save(Target, f64, Enforcement),
}

enum Reply {
    Members(Vec<Member>, Vec<Invitation>),
    Spending(Vec<Member>, Vec<Budget>, Vec<Usage>),
    Created(OrgInviteCreated),
    Revoked(String),
    Changed(Member),
    Offboarded(String),
    Saved(Budget),
}

impl Operation {
    fn tab(&self) -> &'static str {
        match self {
            Self::Spending | Self::Save(..) => "budgets",
            _ => "members",
        }
    }
    async fn execute(self, client: OrgHttpClient, cfg: OrgConfig) -> Result<Reply, Failure> {
        match self {
            Self::Members | Self::Spending => {
                let members = client.members().await?;
                if !members
                    .iter()
                    .any(|m| m.person.id == cfg.user_id && m.active && m.person.role == cfg.role)
                {
                    return Err(Failure::Denied);
                }
                if matches!(self, Self::Members) {
                    Ok(Reply::Members(members, client.invitations().await?))
                } else {
                    let caps = client.budgets().await?;
                    Ok(Reply::Spending(members, caps, client.usage().await?))
                }
            }
            Self::Create(invite) => client
                .invite(&invite, &cfg.org_id)
                .await
                .map(Reply::Created),
            Self::Change(id, change) => client.change_member(&id, change).await.map(Reply::Changed),
            Self::Offboard(id) => {
                client.offboard_member(&id).await?;
                Ok(Reply::Offboarded(id))
            }
            Self::Revoke(id) => {
                client.revoke_invitation(&id).await?;
                Ok(Reply::Revoked(id))
            }
            Self::Save(target, amount, mode) => client
                .put_budget(&target, amount, mode)
                .await
                .map(Reply::Saved),
        }
    }
}

pub(super) fn select(w: &AppWindow) {
    let c = w.global::<OrgConsole>();
    c.set_question("".into());
    c.set_confirm_label("".into());
    c.set_notice("".into());
    DATA.with_borrow_mut(|d| d.pending = None);
    let b = w.global::<OrgBridge>();
    match b.get_active_tab().as_str() {
        "members" => run(w, Operation::Members),
        "budgets" => run(w, Operation::Spending),
        _ => {}
    }
}

fn run(w: &AppWindow, op: Operation) {
    let c = w.global::<OrgConsole>();
    let b = w.global::<OrgBridge>();
    let tab = op.tab();
    if !c.get_editable() || b.get_active_tab() != tab {
        return;
    }
    let Some((runtime, client, cfg)) = super::current_client(w) else {
        return;
    };
    if !cfg.has_session()
        || !cfg.is_org_admin()
        || !c.get_allowed()
        || cfg.user_id != b.get_user_id().as_str()
        || cfg.role != b.get_user_role().as_str()
    {
        return;
    }
    let generation = epoch();
    c.set_loading(true);
    c.set_error("".into());
    let creating = matches!(op, Operation::Create(_));
    let task = runtime.spawn(async move {
        let reply = op.execute(client, cfg).await;
        let _ = slint::invoke_from_event_loop(move || complete(generation, tab, creating, reply));
    });
    DATA.with_borrow_mut(|d| d.task = Some(task));
}

fn complete(generation: u64, tab: &str, creating: bool, reply: Result<Reply, Failure>) {
    if epoch() != generation {
        return;
    }
    let Some(w) = crate::window() else { return };
    let c = w.global::<OrgConsole>();
    let b = w.global::<OrgBridge>();
    if !c.get_allowed() {
        reset(&w);
        return;
    }
    c.set_loading(false);
    DATA.with_borrow_mut(|d| d.task = None);
    let changed_tab = b.get_active_tab() != tab;
    let reload = match reply {
        Ok(reply) => apply(&w, reply),
        Err(Failure::Denied) => {
            denied(&w);
            return;
        }
        Err(_) => {
            c.set_notice("".into());
            let message = if creating {
                // i18n: Members, invite response lost. Read the list before attempting another creation.
                tr!("Invite unconfirmed. Reload the list before creating another.")
            } else {
                // i18n: Organization, request failed. Reload only reads the latest server data.
                tr!("Request failed. Reload to check the latest data.")
            };
            c.set_error(message.into());
            false
        }
    };
    if changed_tab {
        select(&w);
    } else if reload {
        run(&w, Operation::Members);
    }
}

// Both actions also revoke invitations. Drop stale controls before reloading,
// including when the subsequent directory read fails.
fn invalidate_access(w: &AppWindow, id: &str) {
    let b = w.global::<OrgBridge>();
    let affected = DATA.with_borrow_mut(|d| {
        let receipt_affected = d
            .members
            .iter()
            .find(|m| m.person.id == id)
            .is_some_and(|member| {
                d.invites.iter().any(|i| {
                    i.person.id == d.receipt
                        && i.person.email.eq_ignore_ascii_case(&member.person.email)
                })
            });
        d.members.clear();
        d.invites.clear();
        receipt_affected
    });
    if affected {
        hide_receipt(&b);
    }
    b.set_directory_users(Default::default());
    w.global::<OrgConsole>().set_people(Default::default());
}

fn apply(w: &AppWindow, reply: Reply) -> bool {
    let c = w.global::<OrgConsole>();
    let b = w.global::<OrgBridge>();
    match reply {
        Reply::Members(members, invites) => {
            let closed = DATA.with_borrow_mut(|d| {
                d.members = members;
                d.invites = invites;
                d.invites
                    .iter()
                    .any(|i| i.person.id == d.receipt && i.status != "pending")
            });
            if closed {
                hide_receipt(&b);
            }
            rows::people(w);
        }
        Reply::Spending(members, caps, usage) => {
            DATA.with_borrow_mut(|d| {
                d.members = members;
                d.budgets = caps;
                d.usage = usage;
            });
            rows::spending(w);
        }
        Reply::Created(created) => {
            DATA.with_borrow_mut(|d| d.receipt = created.invite_id);
            clear_invite(&b, &c);
            b.set_created_invite_code(created.code.into());
            b.set_created_invite_url(created.join_url.into());
            return true;
        }
        Reply::Offboarded(id) => {
            invalidate_access(w, &id);
            // i18n: Members, successful completion of offboarding
            c.set_notice(tr!("Member offboarded").into());
            return true;
        }
        Reply::Changed(member) => {
            // i18n: Members, confirmation that the account update succeeded
            c.set_notice(tr!("Member updated").into());
            if !member.active {
                invalidate_access(w, &member.person.id);
                return true;
            }
            DATA.with_borrow_mut(|d| {
                if let Some(old) = d
                    .members
                    .iter_mut()
                    .find(|m| m.person.id == member.person.id)
                {
                    *old = member;
                }
            });
            rows::people(w);
        }
        Reply::Revoked(id) => {
            if DATA.with_borrow(|d| d.receipt == id) {
                hide_receipt(&b);
            }
            DATA.with_borrow_mut(|d| {
                if let Some(i) = d.invites.iter_mut().find(|i| i.person.id == id) {
                    i.status = "revoked".into();
                }
            });
            rows::people(w);
            // i18n: Members, confirms the code can no longer be redeemed
            c.set_notice(tr!("Invitation revoked").into());
        }
        Reply::Saved(budget) => {
            DATA.with_borrow_mut(|d| {
                d.budgets.retain(|v| v.target != budget.target);
                d.budgets.push(budget);
            });
            rows::spending(w);
            // i18n: Usage and budgets, confirms the monthly limit was saved
            c.set_notice(tr!("Budget saved").into());
        }
    }
    false
}

pub(super) fn wire(w: &AppWindow) {
    actions::wire(w);
}
