//! The order tables are written in, and which foreign keys have to wait.

/// A foreign key between two tables of the plan, by their place in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub child: usize,
    pub parent: usize,
    pub name: String,
    pub columns: Vec<String>,
    /// Its columns can be empty for a while: nullable, not part of the key,
    /// in a table whose rows can be found again.
    pub breakable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Order {
    /// Parents before children.
    pub tables: Vec<usize>,
    /// Links written in a second pass, by their place in the input.
    pub deferred: Vec<usize>,
    /// Links that close a circle and cannot wait.
    pub stuck: Vec<usize>,
}

pub fn order(tables: usize, links: &[Link]) -> Order {
    let mut out = Order::default();
    let mut active: Vec<usize> = Vec::new();
    for (at, link) in links.iter().enumerate() {
        if link.child != link.parent {
            active.push(at);
        } else if link.breakable {
            out.deferred.push(at);
        } else {
            out.stuck.push(at);
        }
    }
    let mut placed = vec![false; tables];
    while out.tables.len() < tables {
        let ready = (0..tables).find(|table| {
            !placed[*table]
                && active
                    .iter()
                    .all(|at| links[*at].child != *table || placed[links[*at].parent])
        });
        if let Some(table) = ready {
            placed[table] = true;
            out.tables.push(table);
            continue;
        }
        // Every table left waits for another one: open one link of a circle.
        let circle: Vec<usize> = active
            .iter()
            .copied()
            .filter(|at| reaches(links, &active, links[*at].parent, links[*at].child))
            .collect();
        let open = circle
            .iter()
            .copied()
            .find(|at| links[*at].breakable)
            .or_else(|| circle.first().copied());
        let Some(open) = open else {
            break;
        };
        if links[open].breakable {
            out.deferred.push(open);
        } else {
            out.stuck.push(open);
        }
        active.retain(|at| *at != open);
    }
    out
}

/// Whether `from` depends on `to`, directly or through other tables.
fn reaches(links: &[Link], active: &[usize], from: usize, to: usize) -> bool {
    let mut seen = vec![from];
    let mut next = 0;
    while let Some(table) = seen.get(next).copied() {
        if table == to {
            return true;
        }
        next += 1;
        for at in active {
            let link = &links[*at];
            if link.child == table && !seen.contains(&link.parent) {
                seen.push(link.parent);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(child: usize, parent: usize, breakable: bool) -> Link {
        Link {
            child,
            parent,
            name: format!("fk_{child}_{parent}"),
            columns: vec!["x".into()],
            breakable,
        }
    }

    #[test]
    fn parents_come_first() {
        let found = order(3, &[link(0, 1, false), link(1, 2, false)]);
        assert_eq!(found.tables, [2, 1, 0]);
        assert!(found.deferred.is_empty() && found.stuck.is_empty());
    }

    #[test]
    fn a_circle_opens_at_the_link_that_can_wait() {
        let found = order(2, &[link(0, 1, false), link(1, 0, true)]);
        assert_eq!(found.deferred, [1]);
        assert_eq!(found.tables, [1, 0]);
        assert!(found.stuck.is_empty());
    }

    #[test]
    fn a_circle_that_cannot_open_is_named_and_a_link_outside_it_is_not() {
        // 2 hangs off the circle of 0 and 1; its own link must stay.
        let found = order(3, &[link(2, 0, true), link(0, 1, false), link(1, 0, false)]);
        assert_eq!(found.stuck, [1]);
        assert!(found.deferred.is_empty());
        assert_eq!(found.tables.len(), 3);
    }

    #[test]
    fn a_table_that_points_at_itself_waits_or_is_refused() {
        assert_eq!(order(1, &[link(0, 0, true)]).deferred, [0]);
        assert_eq!(order(1, &[link(0, 0, false)]).stuck, [0]);
    }
}
