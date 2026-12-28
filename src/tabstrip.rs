//! The tab strip's bookkeeping, kept pure for tests: pinned tabs (always the
//! first `pins` tabs), drag to reorder, close others (hunt A B10).

/// Where a tab dragged from `from` and let go at `x` ends up, given each
/// tab's (left, right) edges. Pinned tabs stay among the pinned ones and the
/// rest among the rest.
pub fn drop_target(edges: &[(f32, f32)], pins: usize, from: usize, x: f32) -> usize {
    let n = edges.len();
    if n == 0 || from >= n {
        return from;
    }
    // The slot between tabs: how many tab centres lie left of x.
    let slot = edges.iter().filter(|(l, r)| (l + r) * 0.5 < x).count();
    let to = if slot > from { slot - 1 } else { slot };
    let pins = pins.min(n);
    if from < pins {
        to.min(pins.saturating_sub(1))
    } else {
        to.clamp(pins, n - 1)
    }
}

/// The insertion line to draw while dragging: the slot index (0..=n) the
/// tab would go to, for [`drop_target`]'s `to`.
pub fn marker_slot(from: usize, to: usize) -> usize {
    if to > from {
        to + 1
    } else {
        to
    }
}

/// Where `active` is after the tab at `from` moved to `to`.
pub fn follow(active: usize, from: usize, to: usize) -> usize {
    if active == from {
        to
    } else if from < active && active <= to {
        active - 1
    } else if to <= active && active < from {
        active + 1
    } else {
        active
    }
}

/// Move a tab, keeping `active` on the same tab.
pub fn move_tab<T>(tabs: &mut Vec<T>, active: &mut usize, from: usize, to: usize) {
    if from >= tabs.len() || to >= tabs.len() || from == to {
        return;
    }
    let t = tabs.remove(from);
    tabs.insert(to, t);
    *active = follow(*active, from, to);
}

/// Pin or unpin tab `i`: pinned tabs move to the end of the pinned run,
/// unpinned ones to the start of the rest.
pub fn toggle_pin<T>(tabs: &mut Vec<T>, active: &mut usize, pins: &mut usize, i: usize) {
    if i >= tabs.len() {
        return;
    }
    *pins = (*pins).min(tabs.len());
    if i < *pins {
        move_tab(tabs, active, i, *pins - 1);
        *pins -= 1;
    } else {
        move_tab(tabs, active, i, *pins);
        *pins += 1;
    }
}

/// Which tabs "Close other tabs" closes: everything but `keep` and the pinned
/// ones, highest index first (so removing them in turn is safe).
pub fn others(n: usize, pins: usize, keep: usize) -> Vec<usize> {
    (0..n).rev().filter(|&i| i != keep && i >= pins).collect()
}

/// "Close tabs to the right": unpinned ones after `i`, highest first.
pub fn to_the_right(n: usize, pins: usize, i: usize) -> Vec<usize> {
    (0..n).rev().filter(|&j| j > i && j >= pins).collect()
}

/// Bookkeeping after tab `i` is removed: (active, pins).
pub fn after_close(active: usize, pins: usize, i: usize, n_after: usize) -> (usize, usize) {
    let pins = if i < pins { pins - 1 } else { pins };
    let active = if active > i || active >= n_after { active.saturating_sub(1) } else { active };
    (active.min(n_after.saturating_sub(1)), pins.min(n_after))
}

/// Tab width so every tab fits: up to `max`, down to `min` (past that the
/// strip scrolls).
pub fn tab_width(avail: f32, n: usize, min: f32, max: f32) -> f32 {
    if n == 0 {
        return max;
    }
    (avail / n as f32).clamp(min, max)
}

/// Saved pinned folders first, in their saved order: returns the new order
/// (indices into `paths`) and how many are pinned.
pub fn pinned_first<P: PartialEq>(paths: &[P], pinned: &[P]) -> (Vec<usize>, usize) {
    let mut order: Vec<usize> = Vec::new();
    for p in pinned {
        if let Some(i) = paths.iter().position(|x| x == p) {
            if !order.contains(&i) {
                order.push(i);
            }
        }
    }
    let pins = order.len();
    let rest: Vec<usize> = (0..paths.len()).filter(|i| !order.contains(i)).collect();
    order.extend(rest);
    (order, pins)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(n: usize) -> Vec<(f32, f32)> {
        (0..n).map(|i| (i as f32 * 100.0, i as f32 * 100.0 + 96.0)).collect()
    }

    #[test]
    fn dragging_lands_between_tabs() {
        let e = edges(4);
        // First tab let go past the last tab's middle: it's last.
        assert_eq!(drop_target(&e, 0, 0, 390.0), 3);
        // Let go over its own place: stays.
        assert_eq!(drop_target(&e, 0, 1, 150.0), 1);
        // Last tab to the front.
        assert_eq!(drop_target(&e, 0, 3, 10.0), 0);
        // Between tab 1 and 2.
        assert_eq!(drop_target(&e, 0, 0, 160.0), 1);
        assert_eq!(drop_target(&e, 0, 3, 160.0), 2);
    }

    #[test]
    fn pinned_and_unpinned_tabs_stay_apart() {
        let e = edges(5);
        // Two pinned: an unpinned one dropped at the front stops after them.
        assert_eq!(drop_target(&e, 2, 4, 0.0), 2);
        // A pinned one dropped at the end stops at the last pinned slot.
        assert_eq!(drop_target(&e, 2, 0, 999.0), 1);
    }

    #[test]
    fn moving_keeps_the_active_tab() {
        let mut t = vec!['a', 'b', 'c', 'd'];
        let mut active = 2; // 'c'
        move_tab(&mut t, &mut active, 0, 3);
        assert_eq!(t, ['b', 'c', 'd', 'a']);
        assert_eq!(t[active], 'c');
        move_tab(&mut t, &mut active, 3, 0);
        assert_eq!(t[active], 'c');
        move_tab(&mut t, &mut active, 1, 2); // move 'c' itself
        assert_eq!(t[active], 'c');
        move_tab(&mut t, &mut active, 9, 0);
        assert_eq!(t.len(), 4);
        for from in 0..4 {
            for to in 0..4 {
                for a in 0..4 {
                    let mut t = vec![0, 1, 2, 3];
                    let mut act = a;
                    move_tab(&mut t, &mut act, from, to);
                    assert_eq!(t[act], a, "from {from} to {to} active {a}");
                }
            }
        }
        assert_eq!(marker_slot(0, 3), 4);
        assert_eq!(marker_slot(3, 0), 0);
    }

    #[test]
    fn pinning_moves_to_the_pinned_run() {
        let mut t = vec!['a', 'b', 'c', 'd'];
        let (mut active, mut pins) = (3, 0);
        toggle_pin(&mut t, &mut active, &mut pins, 3);
        assert_eq!((t.clone(), pins), (vec!['d', 'a', 'b', 'c'], 1));
        assert_eq!(t[active], 'd');
        toggle_pin(&mut t, &mut active, &mut pins, 2);
        assert_eq!((t.clone(), pins), (vec!['d', 'b', 'a', 'c'], 2));
        toggle_pin(&mut t, &mut active, &mut pins, 0);
        assert_eq!((t.clone(), pins), (vec!['b', 'd', 'a', 'c'], 1));
        assert_eq!(t[active], 'd');
    }

    #[test]
    fn close_others_spares_pins() {
        assert_eq!(others(5, 1, 3), vec![4, 2, 1]);
        assert_eq!(others(3, 0, 0), vec![2, 1]);
        assert_eq!(to_the_right(5, 1, 2), vec![4, 3]);
        assert_eq!(to_the_right(5, 3, 0), vec![4, 3]);
        // Closing tab 1 of 4 (now 3) while tab 3 was active: it's index 2 now.
        assert_eq!(after_close(3, 0, 1, 3), (2, 0));
        // Closing a pinned tab.
        assert_eq!(after_close(0, 2, 0, 3), (0, 1));
        // Closing the last, active tab.
        assert_eq!(after_close(3, 0, 3, 3), (2, 0));
    }

    #[test]
    fn widths_shrink_to_fit() {
        assert_eq!(tab_width(1000.0, 3, 90.0, 190.0), 190.0);
        assert_eq!(tab_width(1000.0, 8, 90.0, 190.0), 125.0);
        assert_eq!(tab_width(1000.0, 40, 90.0, 190.0), 90.0);
        assert_eq!(tab_width(1000.0, 0, 90.0, 190.0), 190.0);
    }

    #[test]
    fn saved_pins_come_first() {
        let (order, pins) = pinned_first(&["a", "b", "c", "d"], &["c", "x", "a", "c"]);
        assert_eq!(order, vec![2, 0, 1, 3]);
        assert_eq!(pins, 2);
        assert_eq!(pinned_first::<&str>(&["a"], &[]), (vec![0], 0));
    }
}
