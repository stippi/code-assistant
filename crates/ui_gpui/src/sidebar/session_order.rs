//! The order of sessions in the inbox (the Active view).
//!
//! The user can drag a session to another place; that order is stored in
//! the UI settings. A session that enters the inbox (a new one, or one the
//! user pulled back from the settled ones) goes to the top, newest first,
//! as before. A session that leaves the inbox leaves the stored order, so
//! it surfaces at the top again should it come back. Until the first
//! complete listing, the inbox may hold only the sessions loaded so far;
//! then nothing leaves.

use std::collections::HashSet;
use std::time::SystemTime;

/// Bring `order` in line with the inbox's sessions (`inbox`: each id with
/// when it entered): drop the ids no longer there (only when `complete`,
/// the inbox known in full), and put the new ones at the top, newest first.
/// Returns whether `order` changed.
pub fn sync(order: &mut Vec<String>, inbox: &[(String, SystemTime)], complete: bool) -> bool {
    let mut changed = false;
    if complete {
        let present: HashSet<&str> = inbox.iter().map(|(id, _)| id.as_str()).collect();
        let before = order.len();
        order.retain(|id| present.contains(id.as_str()));
        changed = order.len() != before;
    }

    let known: HashSet<String> = order.iter().cloned().collect();
    let mut new: Vec<&(String, SystemTime)> =
        inbox.iter().filter(|(id, _)| !known.contains(id)).collect();
    if !new.is_empty() {
        new.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        order.splice(0..0, new.into_iter().map(|(id, _)| id.clone()));
        changed = true;
    }
    changed
}

/// Move session `dragged` to where `target` is: dragged upward it lands
/// above the target, dragged downward below it. Returns whether `order`
/// changed.
pub fn move_session(order: &mut Vec<String>, dragged: &str, target: &str) -> bool {
    super::project_order::move_project(order, dragged, target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn ids(order: &[String]) -> Vec<&str> {
        order.iter().map(String::as_str).collect()
    }

    fn inbox(entries: &[(&str, u64)]) -> Vec<(String, SystemTime)> {
        entries
            .iter()
            .map(|(id, secs)| (id.to_string(), at(*secs)))
            .collect()
    }

    #[test]
    fn a_first_start_orders_sessions_newest_first() {
        let mut order = Vec::new();
        assert!(sync(
            &mut order,
            &inbox(&[("old", 1), ("new", 3), ("mid", 2)]),
            true
        ));
        assert_eq!(ids(&order), ["new", "mid", "old"]);
        assert!(!sync(
            &mut order,
            &inbox(&[("old", 1), ("new", 3), ("mid", 2)]),
            true
        ));
    }

    #[test]
    fn moved_sessions_keep_their_place_and_new_ones_come_on_top() {
        let mut order = Vec::new();
        sync(&mut order, &inbox(&[("a", 3), ("b", 2), ("c", 1)]), true);
        assert!(move_session(&mut order, "c", "a"));
        assert_eq!(ids(&order), ["c", "a", "b"]);

        // "b" was settled, "d" is new.
        assert!(sync(
            &mut order,
            &inbox(&[("a", 3), ("c", 1), ("d", 4)]),
            true
        ));
        assert_eq!(ids(&order), ["d", "c", "a"]);

        // "b" comes back: on top again.
        sync(
            &mut order,
            &inbox(&[("a", 3), ("b", 5), ("c", 1), ("d", 4)]),
            true,
        );
        assert_eq!(ids(&order), ["b", "d", "c", "a"]);
    }

    #[test]
    fn before_a_complete_listing_no_session_leaves() {
        let mut order = vec!["old".to_string(), "new".to_string(), "mid".to_string()];
        // Only the session loaded at startup is known yet.
        assert!(!sync(&mut order, &inbox(&[("mid", 2)]), false));
        assert_eq!(ids(&order), ["old", "new", "mid"]);
        // One not in the order yet still comes on top.
        assert!(sync(&mut order, &inbox(&[("mid", 2), ("fresh", 9)]), false));
        assert_eq!(ids(&order), ["fresh", "old", "new", "mid"]);
    }
}
