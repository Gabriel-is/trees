//! Double-clicks that only count when both clicks hit the same thing.
//!
//! egui's `double_clicked()` only checks the time since the last click (0.3 s),
//! not that both clicks landed on the same widget. So clicking one file and
//! then a different one quickly (a fast Ctrl+click multi-select, say) reported
//! a double-click on the second and opened it in its default app, which for an
//! .exe or a script runs it. Every open-on-double-click goes through
//! [`double_clicked`], which also remembers what the last click hit.

use std::hash::{Hash, Hasher};

use eframe::egui;

/// The longest gap between the two clicks, in seconds. egui's own check
/// (0.3 s by default) still applies; this one has a little slack for frame
/// timing since it compares frame times, not event times.
pub const WINDOW: f64 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Last {
    key: u64,
    at: f64,
    double: bool,
}

/// Remembers the last primary click: what it hit and when.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ClickGuard {
    last: Option<Last>,
}

impl ClickGuard {
    /// Note a primary click on `key` at `now`. `egui_double` is egui's own
    /// verdict. Returns true only when it's a double-click on the same key as
    /// the click before. Asking again for the same key in the same frame gives
    /// the same answer.
    pub fn click(&mut self, key: u64, now: f64, egui_double: bool) -> bool {
        if let Some(l) = self.last {
            if l.key == key && l.at == now {
                return l.double;
            }
        }
        let double = egui_double && self.last.is_some_and(|l| l.key == key && now - l.at >= 0.0 && now - l.at <= WINDOW && !l.double);
        self.last = Some(Last { key, at: now, double });
        double
    }
}

pub fn key_of(key: impl Hash) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish()
}

/// Use instead of `resp.double_clicked()`: true only when both clicks of the
/// double-click hit `key` (a path, an item id). Call it for every response
/// that can be double-clicked, every frame, so single clicks get noted too.
pub fn double_clicked(resp: &egui::Response, key: impl Hash) -> bool {
    if !resp.clicked_by(egui::PointerButton::Primary) {
        return false;
    }
    let egui_double = resp.double_clicked();
    let now = resp.ctx.input(|i| i.time);
    let k = key_of(key);
    let id = egui::Id::new("trees-click-guard");
    resp.ctx.data_mut(|d| d.get_temp_mut_or_default::<ClickGuard>(id).click(k, now, egui_double))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_item_twice_is_a_double_click() {
        let mut g = ClickGuard::default();
        assert!(!g.click(1, 10.0, false));
        assert!(g.click(1, 10.2, true));
    }

    #[test]
    fn two_different_items_quickly_is_not() {
        let mut g = ClickGuard::default();
        assert!(!g.click(1, 10.0, false));
        // egui says double, but the first click was on another item.
        assert!(!g.click(2, 10.1, true));
        // The next quick click on item 2 is a real double-click.
        assert!(g.click(2, 10.3, true));
    }

    #[test]
    fn needs_egui_to_agree() {
        let mut g = ClickGuard::default();
        g.click(1, 10.0, false);
        assert!(!g.click(1, 10.1, false));
    }

    #[test]
    fn first_ever_click_is_never_a_double() {
        let mut g = ClickGuard::default();
        assert!(!g.click(1, 0.1, true));
    }

    #[test]
    fn stale_click_on_same_item_does_not_count() {
        let mut g = ClickGuard::default();
        g.click(1, 10.0, false);
        // Some click egui saw elsewhere (not guarded) makes it say double.
        assert!(!g.click(1, 11.0, true));
    }

    #[test]
    fn same_frame_asks_get_the_same_answer() {
        let mut g = ClickGuard::default();
        g.click(1, 10.0, false);
        assert!(g.click(1, 10.2, true));
        assert!(g.click(1, 10.2, true));
        assert!(!g.click(3, 20.0, false));
        assert!(!g.click(3, 20.0, false));
    }

    #[test]
    fn third_quick_click_is_not_a_second_double() {
        let mut g = ClickGuard::default();
        g.click(1, 10.0, false);
        assert!(g.click(1, 10.2, true));
        assert!(!g.click(1, 10.4, true));
    }

    #[test]
    fn keys_hash_stably() {
        let a = std::path::PathBuf::from(r"C:\x\a.txt");
        assert_eq!(key_of(&a), key_of(&a.clone()));
        assert_ne!(key_of(&a), key_of(std::path::PathBuf::from(r"C:\x\b.txt")));
    }
}
