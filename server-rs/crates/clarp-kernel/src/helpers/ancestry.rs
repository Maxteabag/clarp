//! Derive the set of agents with active work below them in one roster snapshot.

/// An agent as [`above_work`] reads the fleet: who it is, who made it, and whether it is a
/// helper at work that is not put away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Line<'a> {
    pub agent_id: &'a str,
    pub parent: Option<&'a str>,
    pub works: bool,
}

/// The agents with a helper at work below them, at any depth: every maker up the line of each
/// agent in `lines` that works (issue 936). A maker is walked through once, so a walk ends at
/// one already counted, and a line that turns back on itself ends too.
pub fn above_work<'a>(lines: &[Line<'a>]) -> std::collections::HashSet<&'a str> {
    fn visit<'a>(
        above: &mut std::collections::HashSet<&'a str>,
        mut maker: Option<&'a str>,
        parent: impl Fn(&str) -> Option<&'a str>,
    ) {
        while let Some(id) = maker
            && above.insert(id)
        {
            maker = parent(id);
        }
    }

    // A large roster can have very few helpers. Eight references fit
    // inline. Count every link so larger families reserve their map once.
    let mut short = [None; 8];
    let mut count = 0;
    let mut first_maker = None;
    let mut same_maker = true;
    for line in lines {
        let Some(parent) = line.parent else { continue };
        if let Some(slot) = short.get_mut(count) {
            *slot = Some(line);
        }
        count += 1;
        if line.works {
            same_maker &= *first_maker.get_or_insert(parent) == parent;
        }
    }

    let mut above = std::collections::HashSet::new();
    let Some(first) = first_maker else {
        return above;
    };
    if count <= short.len() {
        let links = short[..count].iter().flatten();
        for line in links.clone().filter(|line| line.works) {
            // Like collection into a map, the last parent for an ID wins.
            visit(&mut above, line.parent, |id| {
                links
                    .clone()
                    .rev()
                    .find(|link| link.agent_id == id)
                    .and_then(|link| link.parent)
            });
        }
    } else if same_maker
        && !lines
            .iter()
            .any(|line| line.parent.is_some() && line.agent_id == first)
    {
        // All working helpers report to the same root.
        above.insert(first);
    } else {
        let mut parents = std::collections::HashMap::with_capacity(count);
        for line in lines {
            if let Some(parent) = line.parent {
                parents.insert(line.agent_id, parent);
            }
        }
        for line in lines.iter().filter(|line| line.works) {
            visit(&mut above, line.parent, |id| parents.get(id).copied());
        }
    }
    above
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    // Resolve each link by scanning the list. This deliberately makes no
    // assumptions about storage order, unique IDs, or parent availability.
    fn reference<'a>(lines: &[Line<'a>]) -> HashSet<&'a str> {
        let mut found = HashSet::new();
        for worker in lines.iter().filter(|line| line.works) {
            let mut current = worker.parent;
            while let Some(id) = current {
                if !found.insert(id) {
                    break;
                }
                current = lines
                    .iter()
                    .rev()
                    .find(|row| row.agent_id == id && row.parent.is_some())
                    .and_then(|row| row.parent);
            }
        }
        found
    }

    #[test]
    fn sparse_and_dense_families_match_the_parent_walk_on_both_sides_of_the_inline_size() {
        let ids: Vec<_> = (0..128).map(|n| format!("agent-{n}")).collect();
        for size in [0, 1, 2, 7, 8, 9, 16, 42, 100] {
            for shape in 0..48 {
                let mut rows: Vec<_> = (0..size)
                    .map(|i| Line {
                        agent_id: &ids[i],
                        parent: Some(&ids[(i * 11 + shape) % (size + 2)]),
                        works: (i + shape) % 3 == 0,
                    })
                    .collect();
                if size > 1 && shape % 2 == 0 {
                    rows[0].agent_id = rows[size - 1].agent_id;
                }
                rows.extend(ids.iter().skip(100).map(|id| Line {
                    agent_id: id,
                    parent: None,
                    works: true,
                }));
                assert_eq!(above_work(&rows), reference(&rows));
                rows.reverse();
                assert_eq!(above_work(&rows), reference(&rows));
            }
        }
    }

    #[test]
    fn one_shared_maker_can_itself_be_a_helper() {
        let mut rows = vec![
            Line {
                agent_id: "leaf",
                parent: Some("parent"),
                works: true
            };
            40
        ];
        assert_eq!(above_work(&rows), HashSet::from(["parent"]));
        rows.push(Line {
            agent_id: "parent",
            parent: Some("top"),
            works: false,
        });
        assert_eq!(above_work(&rows), HashSet::from(["parent", "top"]));
        for row in &mut rows {
            row.works = false;
        }
        assert!(above_work(&rows).is_empty());
    }
}
