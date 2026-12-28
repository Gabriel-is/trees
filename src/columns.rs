//! The details view's columns: which ones show, in what order, how wide.
//! Pure layout logic (no egui) so it can be tested; browser.rs draws it.
//!
//! Name is always there and takes whatever width is spare, so it never
//! truncates while the view has room. When the columns add up to more than
//! the view, the list scrolls sideways instead of dropping columns.

use serde::{Deserialize, Serialize};

use crate::entries::SortKey;
use crate::settings::ExtraCol;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Col {
    Name,
    Modified,
    Type,
    Size,
    Created,
    Items,
    Subfolders,
    Newest,
    TypeMix,
}

impl Col {
    pub const ALL: [Col; 9] = [Col::Name, Col::Modified, Col::Type, Col::Size, Col::Created, Col::Items, Col::Subfolders, Col::Newest, Col::TypeMix];

    pub fn label(self) -> &'static str {
        match self {
            Col::Name => "Name",
            Col::Modified => "Date modified",
            Col::Type => "Type",
            Col::Size => "Size",
            Col::Created => "Date created",
            Col::Items => "Items",
            Col::Subfolders => "Subfolders",
            Col::Newest => "Newest inside",
            Col::TypeMix => "Type mix",
        }
    }

    pub fn default_width(self) -> f32 {
        match self {
            Col::Name => 260.0,
            Col::Modified | Col::Created => 170.0,
            Col::Type => 150.0,
            Col::Size => 90.0,
            Col::Items => 70.0,
            Col::Subfolders => 86.0,
            Col::Newest => 130.0,
            Col::TypeMix => 110.0,
        }
    }

    pub fn min_width(self) -> f32 {
        match self {
            Col::Name => 120.0,
            _ => 48.0,
        }
    }

    /// The regular sort this column's header sets (None: an extra column).
    pub fn sort_key(self) -> Option<SortKey> {
        match self {
            Col::Name => Some(SortKey::Name),
            Col::Modified => Some(SortKey::Modified),
            Col::Type => Some(SortKey::Type),
            Col::Size => Some(SortKey::Size),
            Col::Created => Some(SortKey::Created),
            _ => None,
        }
    }

    /// The folder column this is (counted lazily per folder).
    pub fn extra(self) -> Option<ExtraCol> {
        match self {
            Col::Items => Some(ExtraCol::Items),
            Col::Subfolders => Some(ExtraCol::Subfolders),
            Col::Newest => Some(ExtraCol::Newest),
            Col::TypeMix => Some(ExtraCol::TypeMix),
            _ => None,
        }
    }

    pub fn from_extra(c: ExtraCol) -> Option<Col> {
        match c {
            ExtraCol::Items => Some(Col::Items),
            ExtraCol::Subfolders => Some(Col::Subfolders),
            ExtraCol::Newest => Some(Col::Newest),
            ExtraCol::TypeMix => Some(Col::TypeMix),
            ExtraCol::FolderSize => None,
        }
    }

    pub fn right_aligned(self) -> bool {
        matches!(self, Col::Size | Col::Items | Col::Subfolders)
    }
}

pub const MAX_WIDTH: f32 = 1200.0;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColSpec {
    pub col: Col,
    pub width: f32,
}

impl ColSpec {
    pub fn new(col: Col) -> Self {
        ColSpec { col, width: col.default_width() }
    }
}

/// Name, Date modified, Type, Size: what Explorer shows.
pub fn defaults() -> Vec<ColSpec> {
    [Col::Name, Col::Modified, Col::Type, Col::Size].into_iter().map(ColSpec::new).collect()
}

/// From settings saved before columns could move: the three fixed widths
/// (date, type, size) and the ticked folder columns.
pub fn migrate(old: [f32; 3], extra: &[ExtraCol]) -> Vec<ColSpec> {
    let mut v = vec![ColSpec::new(Col::Name), ColSpec { col: Col::Modified, width: old[0] }, ColSpec { col: Col::Type, width: old[1] }, ColSpec { col: Col::Size, width: old[2] }];
    // In the order the old build drew them.
    for c in ExtraCol::ALL {
        if extra.contains(&c) {
            if let Some(col) = Col::from_extra(c) {
                v.push(ColSpec::new(col));
            }
        }
    }
    normalize(&mut v);
    v
}

/// Make a saved list safe to draw: sane widths, no repeats, Name present.
pub fn normalize(v: &mut Vec<ColSpec>) {
    let mut seen = Vec::with_capacity(v.len());
    v.retain(|s| {
        if seen.contains(&s.col) {
            false
        } else {
            seen.push(s.col);
            true
        }
    });
    for s in v.iter_mut() {
        s.width = if s.width.is_finite() { s.width.clamp(s.col.min_width(), MAX_WIDTH) } else { s.col.default_width() };
    }
    if !v.iter().any(|s| s.col == Col::Name) {
        v.insert(0, ColSpec::new(Col::Name));
    }
}

pub fn shows(v: &[ColSpec], c: Col) -> bool {
    v.iter().any(|s| s.col == c)
}

/// Header menu: show or hide a column. Name can't be hidden; a column
/// coming back goes at the end with its default width.
pub fn toggle(v: &mut Vec<ColSpec>, c: Col) {
    if c == Col::Name {
        return;
    }
    if shows(v, c) {
        v.retain(|s| s.col != c);
    } else {
        v.push(ColSpec::new(c));
    }
}

/// A column placed on screen, x from the left of the list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placed {
    pub col: Col,
    pub x: f32,
    pub w: f32,
}

impl Placed {
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
}

/// Lay the columns out in `avail` width. Name takes the spare width; the
/// returned total is wider than `avail` when the list must scroll sideways.
pub fn layout(v: &[ColSpec], avail: f32) -> (Vec<Placed>, f32) {
    let others: f32 = v.iter().filter(|s| s.col != Col::Name).map(|s| s.width).sum();
    let mut x = 0.0;
    let mut out = Vec::with_capacity(v.len());
    for s in v {
        let w = if s.col == Col::Name { s.width.max(avail - others).max(Col::Name.min_width()) } else { s.width };
        out.push(Placed { col: s.col, x, w });
        x += w;
    }
    (out, x)
}

/// The slot a header dragged to `x` lands in: the column under `x`
/// (clamped to the ends).
pub fn drop_index(placed: &[Placed], x: f32) -> usize {
    if placed.is_empty() {
        return 0;
    }
    placed.iter().position(|p| x < p.right()).unwrap_or(placed.len() - 1)
}

/// Set a column's width from a drag on its right edge.
pub fn resize(v: &mut [ColSpec], i: usize, w: f32) {
    if let Some(s) = v.get_mut(i) {
        s.width = w.clamp(s.col.min_width(), MAX_WIDTH);
    }
}

/// The width that shows the widest cell (and the header) in full.
pub fn fit_width(c: Col, widest_cell: f32, header: f32) -> f32 {
    (widest_cell.max(header) + 20.0).clamp(c.min_width(), MAX_WIDTH)
}

/// Session state for the header: sideways scroll and a header being dragged.
#[derive(Default)]
pub struct ColUi {
    /// The list's sideways scroll (the header follows it).
    pub hoff: f32,
    /// Index of the header being dragged to a new place.
    pub dragging: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_fills_the_spare_width() {
        let v = defaults();
        let (p, total) = layout(&v, 1000.0);
        assert_eq!(p[0].col, Col::Name);
        assert_eq!(p[0].w, 1000.0 - 170.0 - 150.0 - 90.0);
        assert_eq!(total, 1000.0);
        // Columns butt up against each other.
        for w in p.windows(2) {
            assert_eq!(w[0].right(), w[1].x);
        }
    }

    #[test]
    fn too_narrow_scrolls_instead_of_dropping_columns() {
        // Hunt A A8/A9: columns used to fall off or be dropped silently.
        let mut v = defaults();
        for c in [Col::Items, Col::Subfolders, Col::Newest, Col::TypeMix] {
            toggle(&mut v, c);
        }
        let (p, total) = layout(&v, 500.0);
        assert_eq!(p.len(), 8, "every ticked column is placed");
        assert!(total > 500.0, "wider than the view: scroll sideways");
        assert_eq!(p[0].w, 260.0, "Name keeps its own width, not less");
    }

    #[test]
    fn name_can_move_but_not_go() {
        let mut v = defaults();
        toggle(&mut v, Col::Name);
        assert!(shows(&v, Col::Name));
        crate::settings::move_item(&mut v, 0, 3);
        let (p, _) = layout(&v, 900.0);
        assert_eq!(p[3].col, Col::Name);
        assert_eq!(p[3].w, 900.0 - 170.0 - 150.0 - 90.0, "Name still flexes wherever it sits");
        toggle(&mut v, Col::Type);
        assert!(!shows(&v, Col::Type));
        toggle(&mut v, Col::Type);
        assert_eq!(v.last().unwrap().col, Col::Type, "comes back at the end");
    }

    #[test]
    fn old_settings_migrate() {
        let v = migrate([200.0, 120.0, 80.0], &[ExtraCol::FolderSize, ExtraCol::TypeMix, ExtraCol::Items]);
        let cols: Vec<Col> = v.iter().map(|s| s.col).collect();
        assert_eq!(cols, [Col::Name, Col::Modified, Col::Type, Col::Size, Col::Items, Col::TypeMix]);
        assert_eq!(v[1].width, 200.0);
        assert_eq!(v[3].width, 80.0);
    }

    #[test]
    fn normalize_cleans_bad_lists() {
        let mut v = vec![ColSpec { col: Col::Size, width: f32::NAN }, ColSpec { col: Col::Size, width: 90.0 }, ColSpec { col: Col::Type, width: 5.0 }, ColSpec { col: Col::Items, width: 1e9 }];
        normalize(&mut v);
        let cols: Vec<Col> = v.iter().map(|s| s.col).collect();
        assert_eq!(cols, [Col::Name, Col::Size, Col::Type, Col::Items]);
        assert_eq!(v[1].width, Col::Size.default_width());
        assert_eq!(v[2].width, Col::Type.min_width());
        assert_eq!(v[3].width, MAX_WIDTH);
    }

    #[test]
    fn drop_slots_and_resizing() {
        let v = defaults();
        let (p, _) = layout(&v, 1000.0);
        assert_eq!(drop_index(&p, -50.0), 0);
        assert_eq!(drop_index(&p, 10.0), 0);
        assert_eq!(drop_index(&p, p[2].x + 1.0), 2);
        assert_eq!(drop_index(&p, 5000.0), 3);
        let mut v = v;
        resize(&mut v, 1, 3.0);
        assert_eq!(v[1].width, Col::Modified.min_width());
        resize(&mut v, 9, 100.0); // out of range: nothing
        assert_eq!(fit_width(Col::Size, 40.0, 30.0), 60.0);
        assert_eq!(fit_width(Col::Size, 1.0, 1.0), Col::Size.min_width());
    }

    #[test]
    fn columns_round_trip_as_json() {
        let mut v = defaults();
        toggle(&mut v, Col::Created);
        let back: Vec<ColSpec> = serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(back, v);
    }
}
