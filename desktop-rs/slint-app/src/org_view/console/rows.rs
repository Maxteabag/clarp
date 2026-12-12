use super::*;
use crate::{CapRow, MemberRow, UsageRow};
use clarp_core::i18n::{current, format};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn role(role: &str) -> String {
    match role {
        // i18n: Organization, role for a regular member
        "member" => tr!("Member"),
        // i18n: Organization, role with administration rights in assigned groups
        "group_admin" => tr!("Group admin"),
        // i18n: Organization, administrator for the entire organization
        "org_admin" => tr!("Organization admin"),
        // i18n: Organization, highest privilege role
        "org_owner" => tr!("Owner"),
        // i18n: Organization, invited outsider with limited access
        "external_guest" => tr!("External guest"),
        "" => String::new(),
        // i18n: Organization, server returned a role this app cannot assign
        _ => tr!("Unknown role"),
    }
}

pub(super) fn manageable(p: &Person, cfg: &OrgConfig) -> bool {
    p.id != cfg.user_id
        && cfg.has_session()
        && cfg.is_org_admin()
        && ROLES.contains(&p.role.as_str())
        && (p.role != "org_owner" || cfg.is_org_owner())
}

fn person(p: &Person) -> MemberRow {
    let groups = if p.groups.is_empty() {
        // i18n: Members, this account or invitation has no group assignments
        tr!("No groups")
    } else {
        // i18n: Members, list of group slugs
        tr!("Groups: {}", p.groups.join(", "))
    };
    MemberRow {
        id: p.id.clone().into(),
        name: p.name.clone().into(),
        email: p.email.clone().into(),
        role: role(&p.role).into(),
        role_index: ROLES
            .iter()
            .position(|r| *r == p.role)
            .map_or(-1, |i| i as i32),
        detail: groups.into(),
        ..Default::default()
    }
}

fn account(m: &Member, cfg: &OrgConfig) -> MemberRow {
    let mut r = person(&m.person);
    r.active = m.active;
    r.manageable = manageable(&m.person, cfg);
    r.tone = if r.active { "good" } else { "danger" }.into();
    r.status = if r.active {
        // i18n: Members, badge for an enabled account
        tr!("Active")
    } else {
        // i18n: Members, badge for a disabled account
        tr!("Disabled")
    }
    .into();
    let host = match m.host_name.as_ref().or(m.host_id.as_ref()) {
        // i18n: Members, assigned managed Host's name or identifier
        Some(name) => tr!("Host: {}", name),
        // i18n: Members, this member has no managed Host
        None => tr!("No Host assigned"),
    };
    r.detail = format!("{} · {host}", r.detail).into();
    r
}

fn invitation(i: &Invitation) -> MemberRow {
    let mut r = person(&i.person);
    r.invitation = true;
    r.revocable = i.status == "pending" && i.person.role != "org_owner";
    let (status, tone) = match i.status.as_str() {
        // i18n: Members, invitation awaiting redemption
        "pending" => (tr!("Pending"), "warn"),
        // i18n: Members, invitation has already been used
        "accepted" => (tr!("Accepted"), "good"),
        // i18n: Members, invitation past expiry
        "expired" => (tr!("Expired"), "muted"),
        // i18n: Members, invitation withdrawn by an administrator
        _ => (tr!("Revoked"), "danger"),
    };
    r.status = status.into();
    r.tone = tone.into();
    if r.revocable
        && let Some(at) = chrono::DateTime::from_timestamp_millis(i.expires_at)
    {
        let day = at.with_timezone(&chrono::Local).date_naive();
        // i18n: Members, expiry date of a pending invitation
        let expiry = tr!("Expires {}", format::date(current(), day));
        r.detail = format!("{} · {expiry}", r.detail).into();
    }
    r
}

pub(super) fn people(w: &AppWindow) {
    let c = w.global::<OrgConsole>();
    let query = c.get_query().trim().to_lowercase();
    let cfg = STATE.with_borrow(|s| s.config.clone());
    let items = DATA.with_borrow(|d| {
        d.members
            .iter()
            .map(|m| account(m, &cfg))
            .chain(d.invites.iter().map(invitation))
            .filter(|row| {
                [
                    &row.name,
                    &row.email,
                    &row.id,
                    &row.status,
                    &row.role,
                    &row.detail,
                ]
                .iter()
                .any(|s| s.to_lowercase().contains(&query))
            })
            .collect()
    });
    // A filtered row must never inherit another person's selected role.
    c.set_people(model(items));
}

fn service(service: &str) -> String {
    match service {
        // i18n: Usage, large language model service
        "llm" => tr!("Language models"),
        // i18n: Usage, real-time spoken conversation service
        "live_voice" => tr!("Live voice"),
        // i18n: Usage, speech synthesis service
        "tts" => tr!("Text to speech"),
        // i18n: Usage, transcription service
        "stt" => tr!("Speech to text"),
        other => other.into(),
    }
}

fn amount(n: f64) -> String {
    let places = if (n * 100.).fract().abs() < 1e-8 {
        2
    } else {
        6
    };
    format::decimal(current(), n, places)
}

fn cost(usd: f64, nok: f64) -> slint::SharedString {
    format!("{} USD · {} NOK", amount(usd), amount(nok)).into()
}

fn target(t: &Target, names: &BTreeMap<&str, String>) -> String {
    match t {
        // i18n: Usage and budgets, name or ID of a specific member
        Target::User(id) => tr!("Member: {}", names.get(id.as_str()).unwrap_or(id)),
        // i18n: Usage and budgets, group identified by its slug
        Target::Group(slug) => tr!("Group: {}", slug),
    }
}

fn usage_row(u: &Usage, names: &BTreeMap<&str, String>) -> UsageRow {
    let tag = current();
    UsageRow {
        user: names
            .get(u.user_id.as_str())
            .unwrap_or(&u.user_id)
            .clone()
            .into(),
        group: match &u.group {
            Some(g) => target(&Target::Group(g.clone()), names),
            // i18n: Usage, costs not associated with a group
            None => tr!("No group"),
        }
        .into(),
        service: service(&u.service).into(),
        // i18n: Usage, unit counts for input, output and cached input for one service
        units: tr!(
            "Input {0} · Output {1} · Cached {2}",
            format::number(tag, u.input),
            format::number(tag, u.output),
            format::number(tag, u.cached)
        )
        .into(),
        cost: cost(u.usd, u.nok),
    }
}

pub(super) fn spending(w: &AppWindow) {
    let c = w.global::<OrgConsole>();
    let index = DATA.with_borrow_mut(|d| {
        let selected = d.targets.get(c.get_target_index() as usize).cloned();
        let names: BTreeMap<_, _> = d
            .members
            .iter()
            .map(|m| {
                let p = &m.person;
                (
                    p.id.as_str(),
                    format!("{} · {} · {}", p.name, p.email, p.id),
                )
            })
            .collect();
        let mut targets = BTreeSet::new();
        for m in &d.members {
            targets.insert(Target::User(m.person.id.clone()));
            targets.extend(m.person.groups.iter().cloned().map(Target::Group));
        }
        targets.extend(d.budgets.iter().map(|b| b.target.clone()));
        // Each service row contributes exactly once, regardless of group memberships.
        let mut totals = (0., 0.);
        let mut usage = Vec::new();
        for u in &d.usage {
            totals.0 += u.usd;
            totals.1 += u.nok;
            targets.insert(Target::User(u.user_id.clone()));
            if let Some(group) = &u.group {
                targets.insert(Target::Group(group.clone()));
            }
            usage.push(usage_row(u, &names));
        }
        c.set_total(cost(totals.0, totals.1));
        c.set_usage(model(usage));
        d.targets = targets.into_iter().collect();
        let labels = d.targets.iter().map(|t| target(t, &names).into()).collect();
        c.set_target_index(-1);
        c.set_targets(model(labels));
        c.set_caps(model(
            d.budgets
                .iter()
                .map(|b| CapRow {
                    target: target(&b.target, &names).into(),
                    // i18n: Usage and budgets, spent amount and monthly limit, both in US dollars
                    spend: tr!("Spent {0} of {1} USD", amount(b.spent), amount(b.monthly)).into(),
                    hard: b.mode == Enforcement::Hard,
                    exceeded: b.exceeded,
                    index: d.targets.binary_search(&b.target).unwrap() as i32,
                })
                .collect(),
        ));
        selected
            .and_then(|t| d.targets.binary_search(&t).ok())
            .map_or(-1, |i| i as i32)
    });
    choose(w, index);
}

pub(super) fn choose(w: &AppWindow, index: i32) {
    let c = w.global::<OrgConsole>();
    DATA.with_borrow(|d| {
        let t = d.targets.get(index as usize);
        let budget = d.budgets.iter().find(|b| Some(&b.target) == t);
        c.set_target_index(if t.is_some() { index } else { -1 });
        c.set_amount(
            budget
                .map(|b| b.monthly.to_string())
                .unwrap_or_default()
                .into(),
        );
        c.set_hard(budget.is_some_and(|b| b.mode == Enforcement::Hard));
    });
}
