use super::*;
use clarp_presenter::org::split_csv;
use slint::Model;

fn ask(w: &AppWindow, op: Operation, question: String) {
    let c = w.global::<OrgConsole>();
    if !c.get_editable() || w.global::<OrgBridge>().get_active_tab() != op.tab() {
        return;
    }
    let label = match &op {
        // i18n: Members, final button to confirm ending access for a departing member
        Operation::Offboard(_) => tr!("Offboard"),
        // i18n: Members, final button to confirm disabling an account
        Operation::Change(_, Change::Active(false)) => tr!("Disable"),
        _ => String::new(),
    };
    c.set_confirm_label(label.into());
    DATA.with_borrow_mut(|d| d.pending = Some(op));
    c.set_question(question.into());
}

enum MemberAction {
    Role(i32),
    Toggle,
    Offboard,
}

fn change(id: &str, action: MemberAction) {
    let Some(w) = crate::window() else { return };
    let cfg = STATE.with_borrow(|s| s.config.clone());
    let Some(member) = DATA.with_borrow(|d| d.members.iter().find(|m| m.person.id == id).cloned())
    else {
        return;
    };
    if !rows::manageable(&member.person, &cfg) {
        return;
    }
    let label = format!("{} ({})", member.person.name, member.person.email);
    let (op, prompt) = if let MemberAction::Role(index) = action {
        let Some(&new) = ROLES.get(index as usize) else {
            return;
        };
        if new == member.person.role || (new == "org_owner" && !cfg.is_org_owner()) {
            return;
        }
        // i18n: Members, confirm a change from the current role to another for this account
        let prompt = tr!(
            "Change {0} from {1} to {2}?",
            label,
            rows::role(&member.person.role),
            rows::role(new)
        );
        (
            Operation::Change(id.into(), Change::Role(new.into())),
            prompt,
        )
    } else if member.active {
        let (op, question) = if matches!(action, MemberAction::Offboard) {
            // i18n: Members, confirm a departing member’s name and email before ending access
            let question = tr!("Offboard {}?", label);
            (Operation::Offboard(id.into()), question)
        } else {
            // i18n: Members, confirm the name and email before disabling an account
            let question = tr!("Disable access for {}?", label);
            (
                Operation::Change(id.into(), Change::Active(false)),
                question,
            )
        };
        // i18n: Members, warning shown for both disabling access and offboarding. Keep Host as a product name.
        let warning = tr!(
            "This signs them out, revokes their invitations and access, and suspends their personal managed Host."
        );
        (op, format!("{question} {warning}"))
    } else if matches!(action, MemberAction::Toggle) {
        // i18n: Members, confirmation before restoring account access
        let prompt = tr!("Restore access for {}?", label);
        (Operation::Change(id.into(), Change::Active(true)), prompt)
    } else {
        return;
    };
    ask(&w, op, prompt);
}

fn create(w: &AppWindow) {
    let b = w.global::<OrgBridge>();
    let c = w.global::<OrgConsole>();
    if !b.get_created_invite_code().is_empty() || !c.get_editable() {
        return;
    }
    let Some(&role) = ROLES.get(c.get_invite_index() as usize) else {
        return;
    };
    let invite = Invite {
        email: b.get_invite_email().trim().into(),
        name: b.get_invite_name().trim().into(),
        role: role.into(),
        groups: split_csv(&b.get_invite_groups()),
        rooms: split_csv(&b.get_invite_rooms()),
    };
    if invite.body().is_none()
        || !invite
            .email
            .split_once('@')
            .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('@'))
        || invite.email.contains(char::is_whitespace)
    {
        // i18n: Members, validation message for incomplete invitation details
        c.set_error(tr!("Enter a valid email address, name and invitation role.").into());
        return;
    }
    if b.get_org_id().is_empty() {
        // i18n: Members, missing organization identifier needed to build the link
        c.set_error(tr!("Check the server on Overview before inviting members.").into());
        return;
    }
    c.set_notice("".into());
    run(w, Operation::Create(invite));
}

fn amount(raw: &str) -> Option<f64> {
    let normalized = raw.trim().replace(',', ".");
    if !normalized.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    normalized
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.)
}

fn save(w: &AppWindow) {
    let c = w.global::<OrgConsole>();
    let index = c.get_target_index() as usize;
    let Some(target) = DATA.with_borrow(|d| d.targets.get(index).cloned()) else {
        return;
    };
    let Some(label) = c.get_targets().row_data(index) else {
        return;
    };
    let Some(value) = amount(&c.get_amount()) else {
        // i18n: Usage and budgets, validation for an invalid monthly cap
        c.set_error(tr!("Enter a non-negative USD amount.").into());
        return;
    };
    let mode = if c.get_hard() {
        Enforcement::Hard
    } else {
        Enforcement::Soft
    };
    let op = Operation::Save(target, value, mode);
    if mode == Enforcement::Hard {
        ask(
            w,
            op,
            // i18n: Usage and budgets, confirm a blocking cap for the selected member or group
            tr!("Set a hard monthly limit of {0} USD for {1}?", value, label),
        );
    } else {
        run(w, op);
    }
}

pub(super) fn wire(w: &AppWindow) {
    let c = w.global::<OrgConsole>();
    c.on_address_edited(|| {
        if let Some(w) = crate::window() {
            reset(&w);
            w.global::<OrgBridge>().set_busy(false);
        }
    });
    c.on_search(|| {
        if let Some(w) = crate::window()
            && w.global::<OrgConsole>().get_allowed()
        {
            rows::people(&w);
        }
    });
    w.global::<OrgBridge>().on_submit_create_invite(|| {
        if let Some(w) = crate::window() {
            create(&w);
        }
    });
    c.on_copy_link(|link| {
        let Some(w) = crate::window() else { return };
        let c = w.global::<OrgConsole>();
        let b = w.global::<OrgBridge>();
        let text = if link {
            b.get_created_invite_url()
        } else {
            b.get_created_invite_code()
        };
        if !c.get_allowed() || text.is_empty() {
            return;
        }
        if crate::platform::clipboard::copy(&text).is_ok() {
            // i18n: Members, confirmation after copying a code or link
            c.set_notice(tr!("Copied").into());
        } else {
            // i18n: Members, the invitation could not be copied to the clipboard
            c.set_error(tr!("Could not copy the invitation").into());
        }
    });
    c.on_hide_code(|| {
        if let Some(w) = crate::window() {
            hide_receipt(&w.global::<OrgBridge>());
            w.global::<OrgConsole>().set_notice("".into());
        }
    });
    c.on_change_role(|id, index| change(&id, MemberAction::Role(index)));
    c.on_toggle_active(|id| change(&id, MemberAction::Toggle));
    c.on_offboard(|id| change(&id, MemberAction::Offboard));
    c.on_revoke(|id| {
        let Some(w) = crate::window() else { return };
        let email = DATA.with_borrow(|d| {
            d.invites
                .iter()
                .find(|i| {
                    i.person.id == id.as_str()
                        && i.status == "pending"
                        && i.person.role != "org_owner"
                })
                .map(|i| i.person.email.clone())
        });
        if let Some(email) = email {
            ask(
                &w,
                Operation::Revoke(id.to_string()),
                // i18n: Members, confirm withdrawal of an unredeemed invite
                tr!("Revoke the invitation for {}?", email),
            );
        }
    });
    c.on_confirm(|confirmed| {
        let Some(w) = crate::window() else { return };
        let op = DATA.with_borrow_mut(|d| d.pending.take());
        w.global::<OrgConsole>().set_question("".into());
        w.global::<OrgConsole>().set_confirm_label("".into());
        if confirmed && let Some(op) = op {
            run(&w, op);
        }
    });
    c.on_choose_target(|index| {
        if let Some(w) = crate::window()
            && w.global::<OrgConsole>().get_editable()
        {
            rows::choose(&w, index);
        }
    });
    c.on_save_cap(|| {
        if let Some(w) = crate::window() {
            save(&w);
        }
    });
}
