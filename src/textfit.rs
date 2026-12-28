//! Fitting labels and tabs into the room there is. Pure logic (widths come
//! from a measuring closure) so it can be tested without a window.

/// Split a drive label into its name and the " (X:)" at the end, if any.
pub fn split_drive_suffix(label: &str) -> (&str, &str) {
    if let Some(i) = label.rfind(" (") {
        let tail = &label[i..];
        if tail.ends_with(":)") && tail.chars().count() <= 8 {
            return (&label[..i], tail);
        }
    }
    (label, "")
}

/// `s` cut with "…" to fit `max_w` (as `measure` reads widths). A drive's
/// "(X:)" always stays: the name part is what gets cut.
pub fn elide_keep_letter(s: &str, max_w: f32, measure: impl Fn(&str) -> f32) -> String {
    if measure(s) <= max_w {
        return s.to_string();
    }
    let (head, tail) = split_drive_suffix(s);
    let chars: Vec<char> = head.chars().collect();
    let with = |n: usize| {
        let kept: String = chars[..n].iter().collect();
        format!("{}…{tail}", kept.trim_end())
    };
    // The longest start of the name that fits with "…" and the letter.
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if measure(&with(mid)) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    with(lo)
}

pub const TAB_MAX: f32 = 190.0;
pub const TAB_MIN: f32 = 110.0;

/// How the tab strip fits `n` tabs into `avail` (with `gap` between them):
/// the tab width, and how many show at once (fewer than `n` = the strip
/// scrolls, with arrows and a list of every tab).
pub fn tab_fit(n: usize, avail: f32, gap: f32) -> (f32, usize) {
    if n == 0 {
        return (TAB_MAX, 0);
    }
    let each = (avail + gap) / n as f32 - gap;
    if each >= TAB_MIN {
        return (each.min(TAB_MAX), n);
    }
    let fit = (((avail + gap) / (TAB_MIN + gap)).floor() as usize).clamp(1, n);
    (TAB_MIN, fit)
}

/// The first tab to show so that `active` is in view, moving as little as
/// possible from `first`.
pub fn tab_window(n: usize, fit: usize, active: usize, first: usize) -> usize {
    if fit >= n {
        return 0;
    }
    let mut first = first.min(n - fit);
    if active < first {
        first = active;
    } else if active >= first + fit {
        first = active + 1 - fit;
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    // A monospace stand-in: 7 points a character.
    fn mono(s: &str) -> f32 {
        s.chars().count() as f32 * 7.0
    }

    #[test]
    fn drive_letter_survives_eliding() {
        // BUGS-wed #2: "Seagate Desktop Drive (…" lost its letter.
        let s = "Seagate Desktop Drive (E:)";
        assert_eq!(elide_keep_letter(s, 1000.0, mono), s, "fits: untouched");
        let cut = elide_keep_letter(s, 15.0 * 7.0, mono);
        assert!(cut.ends_with("… (E:)"), "{cut}");
        assert!(cut.starts_with("Seagate"), "{cut}");
        assert!(mono(&cut) <= 15.0 * 7.0, "{cut}");
        // Even with almost no room the letter is what's left.
        assert_eq!(elide_keep_letter(s, 1.0, mono), "… (E:)");
    }

    #[test]
    fn plain_labels_cut_at_the_end() {
        let cut = elide_keep_letter("A very long pinned folder name", 10.0 * 7.0, mono);
        assert_eq!(cut, "A very lo…");
        assert_eq!(split_drive_suffix("Notes (draft)"), ("Notes (draft)", ""));
        assert_eq!(split_drive_suffix("Local Disk (C:)"), ("Local Disk", " (C:)"));
        // Non-ASCII names cut on characters, not bytes.
        let cut = elide_keep_letter("Фільми й серіали (F:)", 12.0 * 7.0, mono);
        assert!(cut.ends_with("… (F:)") && mono(&cut) <= 84.0, "{cut}");
    }

    #[test]
    fn tabs_shrink_then_scroll() {
        // Hunt A A7: 12 tabs ran off a 1336 px window.
        let (w, fit) = tab_fit(3, 1000.0, 4.0);
        assert_eq!((w, fit), (TAB_MAX, 3));
        let (w, fit) = tab_fit(8, 1000.0, 4.0);
        assert!(w < TAB_MAX && w >= TAB_MIN && fit == 8, "{w}");
        assert!(8.0 * w + 7.0 * 4.0 <= 1000.0 + 0.01);
        let (w, fit) = tab_fit(12, 1000.0, 4.0);
        assert_eq!(w, TAB_MIN);
        assert!(fit < 12 && fit as f32 * (TAB_MIN + 4.0) - 4.0 <= 1000.0, "{fit}");
        assert_eq!(tab_fit(5, 10.0, 4.0).1, 1, "always at least one");
    }

    #[test]
    fn the_active_tab_stays_in_view() {
        assert_eq!(tab_window(12, 8, 11, 0), 4);
        assert_eq!(tab_window(12, 8, 2, 4), 2);
        assert_eq!(tab_window(12, 8, 6, 3), 3, "already in view: no jump");
        assert_eq!(tab_window(12, 8, 0, 50), 0);
        assert_eq!(tab_window(4, 8, 3, 2), 0);
    }
}
