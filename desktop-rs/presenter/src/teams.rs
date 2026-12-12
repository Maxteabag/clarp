//! Pure headless presenter for the Teams surface and edit dialogs.

use std::collections::HashSet;

use clarp_core::json::{self, Object};
use clarp_core::tr;
use serde_json::Value;

use crate::ports::{Presenter, TeamsDataPort};

// i18n-screen: teams

/// Parsed RGBA color from `#rgb`, `#rrggbb`, or `#rrggbbaa`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamRowVm {
    pub id: String,
    pub name: String,
    pub initial: String,
    pub colour: Option<RgbaColor>,
    pub depth: i32,
    pub unread: i32,
    pub subtitle: String,
    pub selected: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamMemberVm {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamMessageVm {
    pub source: String,
    pub text: String,
    pub session: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamsSurfaceVm {
    pub rows: Vec<TeamRowVm>,
    pub selected_id: String,
    pub title: String,
    pub subtitle: String,
    pub members: Vec<TeamMemberVm>,
    pub nudging: bool,
    pub messages: Vec<TeamMessageVm>,
    pub loading: bool,
    pub error: String,
    pub grouped: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamEditVm {
    pub name: String,
    pub color: String,
    pub leader_ids: Vec<String>,
    pub leader_labels: Vec<String>,
    pub leader_index: i32,
}

/// Stateless presenter projecting [`TeamsSurfaceVm`] from a [`TeamsDataPort`].
#[derive(Debug, Default, Clone, Copy)]
pub struct TeamsPresenter;

impl<'a, P: TeamsDataPort + ?Sized> Presenter<(&'a P, bool), TeamsSurfaceVm> for TeamsPresenter {
    fn project(&self, (port, grouped): (&'a P, bool)) -> TeamsSurfaceVm {
        project_teams_surface(port, grouped)
    }
}

fn text(object: &Object, key: &str) -> String {
    json::js_string(object.get(key))
}

fn first_or(value: &str, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_owned()
    } else {
        value.to_owned()
    }
}

pub fn members_of(team: &Object) -> Vec<String> {
    json::array(team, "member_agent_ids")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// `#rgb`, `#rrggbb` or `#rrggbbaa`; `None` for anything else.
pub fn parse_hex_color(value: &str) -> Option<RgbaColor> {
    let hex = value.strip_prefix('#')?;
    let digits: Vec<u8> = hex
        .chars()
        .map(|c| c.to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    let pair = |i: usize| digits[i] * 16 + digits[i + 1];
    match digits.len() {
        3 => Some(RgbaColor {
            r: digits[0] * 17,
            g: digits[1] * 17,
            b: digits[2] * 17,
            a: 255,
        }),
        6 => Some(RgbaColor {
            r: pair(0),
            g: pair(2),
            b: pair(4),
            a: 255,
        }),
        8 => Some(RgbaColor {
            r: pair(0),
            g: pair(2),
            b: pair(4),
            a: pair(6),
        }),
        _ => None,
    }
}

/// Children under their parent when grouped; a team in a malformed cycle still
/// shows, at the top level.
pub fn ordered_teams(teams: &[Value], grouped: bool) -> Vec<(Object, usize)> {
    let source: Vec<&Object> = teams.iter().filter_map(Value::as_object).collect();
    if !grouped {
        return source.into_iter().map(|t| (t.clone(), 0)).collect();
    }
    fn append<'a>(
        team: &'a Object,
        depth: usize,
        source: &[&'a Object],
        seen: &mut HashSet<String>,
        out: &mut Vec<(Object, usize)>,
    ) {
        let key = text(team, "team_id");
        if !seen.insert(key.clone()) {
            return;
        }
        out.push((team.clone(), depth));
        for child in source.iter().filter(|c| text(c, "parent_team_id") == key) {
            append(child, depth + 1, source, seen, out);
        }
    }
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for team in &source {
        let parent = text(team, "parent_team_id");
        if parent.is_empty() || !source.iter().any(|t| text(t, "team_id") == parent) {
            append(team, 0, &source, &mut seen, &mut out);
        }
    }
    for team in &source {
        append(team, 0, &source, &mut seen, &mut out);
    }
    out
}

pub fn project_teams_surface(
    port: &(impl TeamsDataPort + ?Sized),
    grouped: bool,
) -> TeamsSurfaceVm {
    let selected = port.selected_team_id().to_owned();
    let rows: Vec<TeamRowVm> = ordered_teams(port.teams(), grouped)
        .into_iter()
        .map(|(team, depth)| {
            let id = text(&team, "team_id");
            let name = text(&team, "name");
            let latest = text(&team, "latest_message");
            // i18n: Teams list, a team's member count; {n} is the count
            let line = if latest.is_empty() {
                // i18n: Teams, number of members belonging to a team
                tr!("{n} member" | "{n} members" % members_of(&team).len())
            } else {
                latest
            };
            // i18n: Teams list, before the line of a team inside another team (noun)
            let subtitle = if text(&team, "parent_team_id").is_empty() {
                line
            } else {
                // i18n: Teams, label identifying a nested team in the hierarchy
                format!("{} · {line}", tr!("Subteam"))
            };
            TeamRowVm {
                selected: id == selected,
                initial: name
                    .chars()
                    .next()
                    .map_or_else(|| "?".to_owned(), |c| c.to_uppercase().to_string()),
                // i18n: Teams, a team without a name (noun)
                name: if name.is_empty() { tr!("Team") } else { name },
                colour: parse_hex_color(&text(&team, "color")),
                depth: depth as i32,
                unread: json::js_number(team.get("unread_count")) as i32,
                subtitle,
                id,
            }
        })
        .collect();

    let team = port.team(&selected);
    let (title, subtitle, members, nudging) = match team {
        Some(team) => {
            let members = members_of(team);
            let leader = text(team, "leader_agent_id");
            // i18n: Teams list, a team's member count; {n} is the count
            let count = tr!("{n} member" | "{n} members" % members.len());
            let subtitle = if leader.is_empty() {
                count
            } else {
                // i18n: Teams, header line: the team's leader; {} is the agent's name (lowercase, after the member count)
                format!("{count}  ·  {}", tr!("leader {}", port.agent_name_by_id(&leader)))
            };
            let views = members
                .iter()
                .map(|id| TeamMemberVm {
                    id: id.clone(),
                    name: port.agent_name_by_id(id),
                })
                .collect();
            // i18n: Teams, a team without a name (noun)
            (
                // i18n: Teams, fallback heading for a team without a supplied name
                first_or(&text(team, "name"), &tr!("Team")),
                subtitle,
                views,
                json::truthy(team.get("nudge_enabled")),
            )
        }
        // i18n: Teams, title when no team is chosen (imperative)
        None => (tr!("Select a team"), String::new(), Vec::new(), false),
    };

    let messages: Vec<TeamMessageVm> = port
        .team_messages()
        .iter()
        .filter_map(Value::as_object)
        .map(|m| TeamMessageVm {
            // i18n: agent profile, the agent's name when it has none (noun)
            source: first_or(&text(m, "source_name"), &tr!("Agent")),
            text: text(m, "text"),
            session: text(m, "source_session"),
        })
        .collect();

    TeamsSurfaceVm {
        rows,
        selected_id: if team.is_some() {
            selected
        } else {
            String::new()
        },
        title,
        subtitle,
        members,
        nudging,
        messages,
        loading: port.teams_loading(),
        error: port.teams_error().to_owned(),
        grouped,
    }
}

/// Projects the edit-team dialog leader picker choices and pre-selected index.
pub fn project_team_edit(port: &(impl TeamsDataPort + ?Sized)) -> Option<TeamEditVm> {
    let team = port.team(port.selected_team_id())?;
    let members = members_of(team);
    // i18n: Teams, edit dialog: the team has no leader (choice)
    let mut choices = vec![(String::new(), tr!("No leader"))];
    for choice in port.team_agent_choices() {
        let id = choice
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if members.contains(&id) {
            choices.push((
                id,
                choice
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ));
        }
    }
    let leader = text(team, "leader_agent_id");
    let leader_index = choices.iter().position(|(id, _)| *id == leader).unwrap_or(0) as i32;
    let (leader_ids, leader_labels) = choices.into_iter().unzip();
    Some(TeamEditVm {
        name: text(team, "name"),
        color: text(team, "color"),
        leader_ids,
        leader_labels,
        leader_index,
    })
}
