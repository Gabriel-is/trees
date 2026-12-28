//! The tree map's layout: a flowchart of a size tree. Each folder (and
//! file) is a card; a parent is joined to its children by lines as thick as
//! what flows through them (size or file count).
//!
//! Two layouts. Across: depth runs left to right, a parent sits centered on
//! its children. Down: a "hanging" tree, children stacked below their
//! parent and indented one step, the root's children spread over as many
//! columns as the window is wide (each next one into the shortest column).
//! Lines are routed like an org chart: a stub out of the parent, one
//! straight trunk along its children, a short right-angle tap into each
//! (siblings share the trunk, so lines never cross). Auto keeps whichever
//! layout shows more cards at a readable size.
//!
//! Kept cheap and readable with huge folders: a folder shows its biggest
//! few children as cards, the rest fold into one "+K more" card, which can
//! open into a list card (rows, scrolled inside the card); a row can be
//! promoted to a real card. Only open folders show children; the number of
//! cards is capped; a folder's type mix looks only a few levels down.

use std::cmp::Reverse;
use std::collections::HashMap;

use eframe::egui::{pos2, vec2, Pos2, Rect, Vec2};

use crate::entries::{self, Kind};
use crate::space::scan::Node;

/// The value a card is sized by.
pub fn value(n: &Node, by_count: bool) -> u64 {
    if by_count {
        if n.is_dir { n.files } else { n.files.max(1) }
    } else {
        n.size
    }
}

/// Card size (world units: points at scale 1) and the gaps between cards.
pub const CARD_W: f32 = 196.0;
pub const CARD_H: f32 = 60.0;
/// Across: between depth columns, and between cards stacked in one.
const GAP_MAIN: f32 = 76.0;
const GAP_CROSS: f32 = 14.0;
/// Down: between stacked cards, the indent of a child, where the trunk
/// drops (from the parent's left edge), and between the root's columns.
const GAP_V: f32 = 12.0;
pub const INDENT: f32 = 46.0;
pub const TRUNK_IN: f32 = 18.0;
const COL_GAP: f32 = 30.0;
/// Thickest line, across and down (the hanging tree's lines are shorter).
pub const PIPE_MAX: f32 = 22.0;
pub const PIPE_MAX_V: f32 = 12.0;
/// A list card: its header, row height, and rows visible before scrolling.
pub const LIST_HEAD: f32 = 32.0;
pub const ROW_H: f32 = 26.0;
pub const LIST_ROWS: usize = 10;

pub fn list_height(rows: usize) -> f32 {
    LIST_HEAD + rows.min(LIST_ROWS) as f32 * ROW_H + 8.0
}

/// The folded rest of a folder's children.
pub struct More<'a> {
    pub count: usize,
    pub bytes: u64,
    pub files: u64,
    /// The children folded in, biggest first.
    pub rows: Vec<&'a Node>,
    /// Opened into a list card.
    pub listed: bool,
}

/// One card of the flowchart.
pub struct Card<'a> {
    /// Names from the layout's root down (for "+K more": the parent's).
    pub names: Vec<String>,
    /// None for a "+K more" card.
    pub node: Option<&'a Node>,
    pub more: Option<More<'a>>,
    pub depth: usize,
    pub parent: Option<usize>,
    /// World rectangle.
    pub rect: Rect,
    pub value: u64,
    /// A folder with something inside, and whether it's open.
    pub has_kids: bool,
    pub open: bool,
}

/// One line of the routing: an orthogonal polyline in world units.
pub struct Wire {
    pub pts: Vec<Pos2>,
    pub width: f32,
    /// The card whose type colors it (the parent for trunks, the child for taps).
    pub card: usize,
}

pub struct Flow<'a> {
    pub cards: Vec<Card<'a>>,
    pub bounds: Rect,
    pub vertical: bool,
    pub capped: bool,
}

pub struct FlowOpts {
    pub by_count: bool,
    pub vertical: bool,
    /// Children shown per folder before "+K more".
    pub show: usize,
    pub cap: usize,
    /// Down: the width the root's columns spread over.
    pub width: f32,
    pub card_w: f32,
    pub card_h: f32,
}

impl FlowOpts {
    pub fn new(by_count: bool, vertical: bool) -> FlowOpts {
        FlowOpts { by_count, vertical, show: 8, cap: 2500, width: 1200.0, card_w: CARD_W, card_h: CARD_H }
    }
}

/// What the person chose (or the defaults): names are below the layout's root.
pub struct Choices<'f> {
    /// Does a folder show its children? (names, depth, on the biggest-first
    /// spine from the root).
    pub open: &'f dyn Fn(&[String], usize, bool) -> bool,
    /// A child shown as a card though past the first few (promoted from a list).
    pub promoted: &'f dyn Fn(&[String]) -> bool,
    /// A folder's "+K more" opened into a list card.
    pub listed: &'f dyn Fn(&[String]) -> bool,
}

struct Ctx<'b, 'c, 'a> {
    o: &'b FlowOpts,
    ch: &'b Choices<'c>,
    cards: Vec<Card<'a>>,
    next: f32,
    capped: bool,
}

impl<'a> Ctx<'_, '_, 'a> {
    fn full(&mut self) -> bool {
        let f = self.cards.len() >= self.o.cap;
        self.capped |= f;
        f
    }

    /// Across: the next free place down the column, for a card `ext` tall.
    fn leaf(&mut self, ext: f32) -> f32 {
        let c = self.next + ext / 2.0;
        self.next += ext + GAP_CROSS;
        c
    }

    /// The children shown as cards (biggest first) and the rest.
    fn split(&self, n: &Node, names: &[String]) -> (Vec<usize>, Vec<usize>) {
        let mut order: Vec<usize> = (0..n.children.len()).collect();
        if self.o.by_count {
            order.sort_by_key(|&i| Reverse(value(&n.children[i], true)));
        }
        let (mut shown, mut rest) = (Vec::new(), Vec::new());
        for (k, &i) in order.iter().enumerate() {
            let keep = k < self.o.show || {
                let mut nm = names.to_vec();
                nm.push(n.children[i].name.clone());
                (self.ch.promoted)(&nm)
            };
            if keep { shown.push(i) } else { rest.push(i) }
        }
        (shown, rest)
    }

    fn node_card(&self, n: &'a Node, names: Vec<String>, depth: usize, parent: Option<usize>, spine: bool) -> Card<'a> {
        let has_kids = n.is_dir && !n.children.is_empty() && !n.aggregate;
        let open = has_kids && (self.ch.open)(&names, depth, spine);
        let size = vec2(self.o.card_w, self.o.card_h);
        Card { names, node: Some(n), more: None, depth, parent, rect: Rect::from_min_size(Pos2::ZERO, size), value: value(n, self.o.by_count), has_kids, open }
    }

    fn more_card(&self, n: &'a Node, rest: &[usize], names: &[String], depth: usize, parent: usize) -> Card<'a> {
        let rows: Vec<&Node> = rest.iter().map(|&i| &n.children[i]).collect();
        let listed = (self.ch.listed)(names);
        let h = if listed { list_height(rows.len()) } else { self.o.card_h };
        let more = More { count: rows.len(), bytes: rows.iter().map(|r| r.size).sum(), files: rows.iter().map(|r| r.files).sum(), rows, listed };
        let v = more.rows.iter().map(|r| value(r, self.o.by_count)).sum();
        Card { names: names.to_vec(), node: None, more: Some(more), depth, parent: Some(parent), rect: Rect::from_min_size(Pos2::ZERO, vec2(self.o.card_w, h)), value: v, has_kids: false, open: false }
    }
}

/// Across: lay out `n` and below; returns the card's center (y).
fn across<'a>(c: &mut Ctx<'_, '_, 'a>, n: &'a Node, names: Vec<String>, depth: usize, parent: Option<usize>, spine: bool) -> f32 {
    let (w, h) = (c.o.card_w, c.o.card_h);
    let x = depth as f32 * (w + GAP_MAIN);
    let card = c.node_card(n, names.clone(), depth, parent, spine);
    let open = card.open;
    let me = c.cards.len();
    c.cards.push(card);
    let mut span: Option<(f32, f32)> = None;
    if open {
        let (shown, rest) = c.split(n, &names);
        for (k, &i) in shown.iter().enumerate() {
            if c.full() {
                break;
            }
            let ch = &n.children[i];
            let mut nm = names.clone();
            nm.push(ch.name.clone());
            let cy = across(c, ch, nm, depth + 1, Some(me), spine && k == 0);
            span = Some(span.map_or((cy, cy), |(a, _)| (a, cy)));
        }
        if !rest.is_empty() && !c.full() {
            let mut m = c.more_card(n, &rest, &names, depth + 1, me);
            let mh = m.rect.height();
            let cy = c.leaf(mh);
            m.rect = Rect::from_min_size(pos2(x + w + GAP_MAIN, cy - mh / 2.0), vec2(w, mh));
            c.cards.push(m);
            span = Some(span.map_or((cy, cy), |(a, _)| (a, cy)));
        }
    }
    let cy = match span {
        Some((a, b)) => (a + b) / 2.0,
        None => c.leaf(h),
    };
    c.cards[me].rect = Rect::from_min_size(pos2(x, cy - h / 2.0), vec2(w, h));
    cy
}

/// Down: hang `n` and below from (x, y); returns the subtree's bottom.
fn hang<'a>(c: &mut Ctx<'_, '_, 'a>, n: &'a Node, names: Vec<String>, depth: usize, parent: Option<usize>, spine: bool, at: Pos2) -> f32 {
    let mut card = c.node_card(n, names.clone(), depth, parent, spine);
    card.rect = Rect::from_min_size(at, card.rect.size());
    let open = card.open;
    let me = c.cards.len();
    let mut bottom = card.rect.bottom();
    c.cards.push(card);
    if open {
        let (shown, rest) = c.split(n, &names);
        for (k, &i) in shown.iter().enumerate() {
            if c.full() {
                break;
            }
            let ch = &n.children[i];
            let mut nm = names.clone();
            nm.push(ch.name.clone());
            bottom = hang(c, ch, nm, depth + 1, Some(me), spine && k == 0, pos2(at.x + INDENT, bottom + GAP_V));
        }
        if !rest.is_empty() && !c.full() {
            let mut m = c.more_card(n, &rest, &names, depth + 1, me);
            m.rect = Rect::from_min_size(pos2(at.x + INDENT, bottom + GAP_V), m.rect.size());
            bottom = m.rect.bottom();
            c.cards.push(m);
        }
    }
    bottom
}

/// Down, the root: its children's subtrees go into columns, each next one
/// into the shortest column.
fn hanging<'a>(c: &mut Ctx<'_, '_, 'a>, root: &'a Node) {
    let mut card = c.node_card(root, Vec::new(), 0, None, true);
    let h = card.rect.height();
    card.rect = Rect::from_min_size(Pos2::ZERO, card.rect.size());
    let open = card.open;
    c.cards.push(card);
    if !open {
        return;
    }
    let (shown, rest) = c.split(root, &[]);
    let mut items: Vec<(usize, usize)> = Vec::new();
    for (k, &i) in shown.iter().enumerate() {
        if c.full() {
            break;
        }
        let s = c.cards.len();
        let ch = &root.children[i];
        hang(c, ch, vec![ch.name.clone()], 1, Some(0), k == 0, Pos2::ZERO);
        items.push((s, c.cards.len()));
    }
    if !rest.is_empty() && !c.full() {
        let m = c.more_card(root, &rest, &[], 1, 0);
        items.push((c.cards.len(), c.cards.len() + 1));
        c.cards.push(m);
    }
    if items.is_empty() {
        return;
    }
    let blocks: Vec<Rect> = items.iter().map(|&(s, e)| c.cards[s..e].iter().fold(Rect::NOTHING, |b, x| b.union(x.rect))).collect();
    let col_w = blocks.iter().map(|b| b.width()).fold(c.o.card_w, f32::max);
    let pitch = col_w + COL_GAP;
    let cols = (((c.o.width - INDENT + COL_GAP) / pitch).floor().max(1.0) as usize).min(items.len());
    let mut col_y = vec![h + 2.0 * GAP_V; cols];
    for (&(s, e), b) in items.iter().zip(&blocks) {
        let k = (0..cols).min_by(|&a, &b| col_y[a].total_cmp(&col_y[b])).unwrap_or(0);
        let d = vec2(INDENT + k as f32 * pitch, col_y[k]);
        for card in &mut c.cards[s..e] {
            card.rect = card.rect.translate(d);
        }
        col_y[k] += b.height() + GAP_V;
    }
}

/// Lay out `root` as a flowchart.
pub fn flow<'a>(root: &'a Node, ch: &Choices, o: &FlowOpts) -> Flow<'a> {
    let mut c = Ctx { o, ch, cards: Vec::new(), next: 0.0, capped: false };
    if o.vertical {
        hanging(&mut c, root);
    } else {
        across(&mut c, root, Vec::new(), 0, None, true);
    }
    let bounds = c.cards.iter().fold(Rect::NOTHING, |b, x| b.union(x.rect));
    Flow { cards: c.cards, bounds, vertical: o.vertical, capped: c.capped }
}

/// The line thickness for a value `v` of a root worth `root`.
pub fn pipe_width(v: u64, root: u64, max: f32) -> f32 {
    (max * v as f32 / root.max(1) as f32).clamp(1.5, max)
}

/// Org-chart routing for a laid-out flow: per parent a stub, a trunk along
/// its children and a right-angle tap into each. `r` > 0 leaves room for
/// rounded corners (see `rounded`); 0 makes clean sharp joins.
pub fn wires(f: &Flow, root_v: u64, r: f32) -> Vec<Wire> {
    let mut kids: Vec<Vec<usize>> = vec![Vec::new(); f.cards.len()];
    for (i, c) in f.cards.iter().enumerate() {
        if let Some(p) = c.parent {
            kids[p].push(i);
        }
    }
    let max = if f.vertical { PIPE_MAX_V } else { PIPE_MAX };
    let wd = |v: u64| pipe_width(v, root_v, max);
    let mut out = Vec::new();
    // A tap from a trunk at x into a child, turning out of a trunk that runs
    // in direction `dir` (+1 down, -1 up, 0: straight across).
    let tap = |out: &mut Vec<Wire>, x: f32, trunk_w: f32, ci: usize, dir: f32| {
        let cr = f.cards[ci].rect;
        let (cy, tw) = (cr.center().y, wd(f.cards[ci].value));
        let pts = if r > 0.0 && dir != 0.0 { vec![pos2(x, cy - dir * 2.0 * r), pos2(x, cy), pos2(cr.left(), cy)] } else { vec![pos2(x + if r > 0.0 { 0.0 } else { trunk_w / 2.0 }, cy), pos2(cr.left(), cy)] };
        out.push(Wire { pts, width: tw, card: ci });
    };
    for (p, ks) in kids.iter().enumerate() {
        if ks.is_empty() {
            continue;
        }
        let pr = f.cards[p].rect;
        let pw = wd(f.cards[p].value);
        let tw_of = |i: usize| wd(f.cards[i].value);
        if !f.vertical {
            let (tx, py) = (pr.right() + GAP_MAIN / 2.0, pr.center().y);
            let (lo, hi) = ks.iter().fold((f32::MAX, f32::MIN), |(a, b), &i| (a.min(f.cards[i].rect.center().y), b.max(f.cards[i].rect.center().y)));
            let (first, last) = (ks[0], *ks.last().unwrap());
            out.push(Wire { pts: vec![pos2(pr.right(), py), pos2(tx + if r > 0.0 { 0.0 } else { pw / 2.0 }, py)], width: pw, card: p });
            let (a, b) = if r > 0.0 { (lo + r, hi - r) } else { ((lo - tw_of(first) / 2.0).min(py - pw / 2.0), (hi + tw_of(last) / 2.0).max(py + pw / 2.0)) };
            if b > a {
                out.push(Wire { pts: vec![pos2(tx, a), pos2(tx, b)], width: pw, card: p });
            }
            for &i in ks {
                let cy = f.cards[i].rect.center().y;
                let dir = if (cy - py).abs() < 0.5 { 0.0 } else { (cy - py).signum() };
                tap(&mut out, tx, pw, i, dir);
            }
        } else {
            // Children grouped by the trunk they hang from (the root has
            // one per column; the first drops from the parent itself).
            let tx0 = pr.left() + TRUNK_IN;
            let mut groups: Vec<(f32, Vec<usize>)> = Vec::new();
            for &i in ks {
                let x = f.cards[i].rect.left() - INDENT + TRUNK_IN;
                match groups.iter_mut().find(|g| (g.0 - x).abs() < 0.5) {
                    Some(g) => g.1.push(i),
                    None => groups.push((x, vec![i])),
                }
            }
            groups.sort_by(|a, b| a.0.total_cmp(&b.0));
            let bus_y = pr.bottom() + GAP_V;
            let many = groups.len() > 1;
            if many {
                let xl = groups.last().unwrap().0;
                out.push(Wire { pts: vec![pos2(tx0, pr.bottom()), pos2(tx0, bus_y + pw / 2.0)], width: pw, card: p });
                out.push(Wire { pts: vec![pos2(tx0 - if r > 0.0 { 0.0 } else { pw / 2.0 }, bus_y), pos2(xl - r, bus_y)], width: pw, card: p });
            }
            for (x, gk) in &groups {
                let dw = if many { wd(gk.iter().map(|&i| f.cards[i].value).sum()) } else { pw };
                let last = *gk.iter().max_by(|&&a, &&b| f.cards[a].rect.center().y.total_cmp(&f.cards[b].rect.center().y)).unwrap();
                let ly = f.cards[last].rect.center().y;
                let end = if r > 0.0 { ly - r } else { ly + tw_of(last) / 2.0 };
                let from_parent = (x - tx0).abs() < 0.5;
                let pts = if from_parent {
                    vec![pos2(*x, pr.bottom()), pos2(*x, end)]
                } else if r > 0.0 {
                    vec![pos2(x - 2.0 * r, bus_y), pos2(*x, bus_y), pos2(*x, end)]
                } else {
                    vec![pos2(*x, bus_y - pw / 2.0), pos2(*x, end)]
                };
                out.push(Wire { pts, width: dw, card: p });
                for &i in gk {
                    tap(&mut out, *x, dw, i, 1.0);
                }
            }
        }
    }
    out
}

/// A polyline with each corner replaced by an arc of radius up to `r`.
pub fn rounded(pts: &[Pos2], r: f32) -> Vec<Pos2> {
    if pts.len() < 3 || r <= 0.0 {
        return pts.to_vec();
    }
    let mut out = vec![pts[0]];
    for i in 1..pts.len() - 1 {
        let (a, b, c) = (pts[i - 1], pts[i], pts[i + 1]);
        let rr = r.min((a - b).length()).min((c - b).length() / 2.0);
        if rr < 0.5 {
            out.push(b);
            continue;
        }
        let p0 = b + (a - b).normalized() * rr;
        let p1 = b + (c - b).normalized() * rr;
        for k in 0..=8 {
            let t = k as f32 / 8.0;
            let q = p0.to_vec2() * (1.0 - t) * (1.0 - t) + b.to_vec2() * 2.0 * (1.0 - t) * t + p1.to_vec2() * t * t;
            out.push(q.to_pos2());
        }
    }
    out.push(*pts.last().unwrap());
    out
}

/// Curved style: one smooth pipe from the parent's exit into a child.
pub fn curve(parent: Rect, child: Rect, vertical: bool) -> [Pos2; 4] {
    let p3 = child.left_center();
    if vertical {
        let p0 = pos2(parent.left() + TRUNK_IN, parent.bottom());
        [p0, pos2(p0.x, p0.y + (p3.y - p0.y) * 0.75), pos2(p0.x + (p3.x - p0.x) * 0.25, p3.y), p3]
    } else {
        let p0 = parent.right_center();
        let bend = (p3.x - p0.x) * 0.5;
        [p0, p0 + vec2(bend, 0.0), p3 - vec2(bend, 0.0), p3]
    }
}

/// Bend radius of a Curved pipe in the Down layout.
pub const CURVE_R: f32 = 18.0;

/// Curved style, Down layout: one pipe per child that keeps to the rails
/// the other styles use (down the parent's trunk, along the bus to the
/// child's column, down that column's trunk, into the child) with wide
/// bends. A free curve from parent to child cut across the cards between
/// them once the root's children spread over several columns.
pub fn curve_down(parent: Rect, child: Rect) -> Vec<Pos2> {
    let tx0 = parent.left() + TRUNK_IN;
    let x = child.left() - INDENT + TRUNK_IN;
    let cy = child.center().y;
    let raw = if (x - tx0).abs() < 0.5 {
        vec![pos2(tx0, parent.bottom()), pos2(tx0, cy), pos2(child.left(), cy)]
    } else {
        let bus = parent.bottom() + GAP_V;
        vec![pos2(tx0, parent.bottom()), pos2(tx0, bus), pos2(x, bus), pos2(x, cy), pos2(child.left(), cy)]
    };
    rounded(&raw, CURVE_R)
}

/// The scale at which `bounds` fits in `view` (never above 1).
pub fn fit_scale(bounds: Rect, view: Vec2) -> f32 {
    if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return 1.0;
    }
    (view.x / (bounds.width() + 32.0)).min(view.y / (bounds.height() + 32.0)).min(1.0)
}

/// Where the view starts (pan, scale). Across fits the chart, but never
/// below `min_scale` (text stays readable; pan instead). Down never shrinks:
/// it starts at the top left and scrolls.
pub fn start_view(f: &Flow, view: Vec2, min_scale: f32) -> (Vec2, f32) {
    let b = f.bounds;
    if f.vertical || f.cards.is_empty() {
        return (vec2(16.0 - b.left(), 16.0 - b.top()), 1.0);
    }
    let s = fit_scale(b, view).max(min_scale);
    let rc = f.cards[0].rect.center();
    let pan = if b.width() * s <= view.x && b.height() * s <= view.y { view / 2.0 - b.center().to_vec2() * s } else { vec2(16.0 - b.left() * s, view.y / 2.0 - rc.y * s) };
    (pan, s)
}

/// How many cards are whole in view at the start.
pub fn shown_at_start(f: &Flow, view: Vec2, min_scale: f32) -> usize {
    let (pan, s) = start_view(f, view, min_scale);
    let v = Rect::from_min_size(Pos2::ZERO, view).expand(0.5);
    f.cards.iter().filter(|c| v.contains_rect(Rect::from_min_max(c.rect.min * s + pan, c.rect.max * s + pan))).count()
}

/// Auto direction: whichever shows more cards at a readable size.
/// `current` keeps its place unless the other is clearly better.
pub fn pick_vertical(across: &Flow, down: &Flow, view: Vec2, min_scale: f32, current: Option<bool>) -> bool {
    let h = shown_at_start(across, view, min_scale) as f32;
    let v = shown_at_start(down, view, min_scale) as f32;
    match current {
        Some(true) => !(h > v * 1.1),
        Some(false) => v > h * 1.1,
        None => v > h,
    }
}

/// Sizes that suit the window: compact on small ones; on big ones wider
/// cards, more children before "+K more", and more levels open across.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Room {
    pub compact: bool,
    pub card_w: f32,
    pub card_h: f32,
    pub show: usize,
    /// Levels open by default, and depth columns that fit across.
    pub base_depth: usize,
    pub levels: usize,
}

pub fn room(view: Vec2) -> Room {
    let compact = view.x < 900.0 || view.y < 520.0;
    let card_h = if compact { 48.0 } else { CARD_H };
    let card_w = if compact { 168.0 } else { (CARD_W + (view.x - 1400.0).max(0.0) * 0.04).min(260.0) };
    let show = ((view.y / (card_h + GAP_CROSS)).floor() as usize).clamp(if compact { 4 } else { 5 }, 20);
    let levels = (((view.x - 32.0 + GAP_MAIN) / (card_w + GAP_MAIN)).floor().max(1.0)) as usize;
    Room { compact, card_w, card_h, show, base_depth: if compact { 1 } else { 2 }, levels }
}

/// The default for a folder nobody opened or closed: the first levels,
/// and across, the biggest branch further while its next level fits.
pub fn open_by_default(r: &Room, vertical: bool, depth: usize, spine: bool) -> bool {
    depth < r.base_depth || (!vertical && spine && depth + 1 < r.levels)
}

/// The node at `path` (child indices) below `root`.
pub fn at<'a>(root: &'a Node, path: &[u32]) -> Option<&'a Node> {
    let mut n = root;
    for &i in path {
        n = n.children.get(i as usize)?;
    }
    Some(n)
}

/// The names along `path` (child indices) below `root`.
pub fn names(root: &Node, path: &[u32]) -> Vec<String> {
    let mut n = root;
    let mut out = Vec::new();
    for &i in path {
        let Some(c) = n.children.get(i as usize) else { break };
        out.push(c.name.clone());
        n = c;
    }
    out
}

/// A file node's type (the "N smaller files" stand-in has none).
pub fn file_kind(n: &Node) -> Option<Kind> {
    if n.is_dir || n.aggregate || n.unseen {
        return None;
    }
    if n.ts_code {
        return Some(Kind::Code);
    }
    Some(entries::kind_of(&entries::ext_of(&n.name), false))
}

/// Bytes and files per type below a node.
pub type Mix = [(u64, u64); 9];

pub fn kind_index(k: Kind) -> usize {
    match k {
        Kind::Folder => 0,
        Kind::Video => 1,
        Kind::Image => 2,
        Kind::Audio => 3,
        Kind::Document => 4,
        Kind::Code => 5,
        Kind::Archive => 6,
        Kind::App => 7,
        Kind::Other => 8,
    }
}

pub const KINDS: [Kind; 9] = [Kind::Folder, Kind::Video, Kind::Image, Kind::Audio, Kind::Document, Kind::Code, Kind::Archive, Kind::App, Kind::Other];

/// The type mix of the files below `n`, looking at most `levels` folders
/// down and at most `budget` nodes (biggest first, as the tree is sorted).
pub fn mix(n: &Node, levels: usize, budget: usize) -> Mix {
    let mut m: Mix = [(0, 0); 9];
    if let Some(k) = file_kind(n) {
        m[kind_index(k)] = (n.size, 1);
        return m;
    }
    let mut seen = 0usize;
    let mut queue: std::collections::VecDeque<(&Node, usize)> = std::collections::VecDeque::new();
    queue.push_back((n, 0));
    while let Some((x, lvl)) = queue.pop_front() {
        for c in &x.children {
            seen += 1;
            if seen > budget {
                return m;
            }
            if let Some(k) = file_kind(c) {
                let e = &mut m[kind_index(k)];
                e.0 += c.size;
                e.1 += 1;
            } else if c.is_dir && lvl + 1 < levels {
                queue.push_back((c, lvl + 1));
            }
        }
    }
    m
}

/// The type holding most of a mix, by bytes or by count (None: no files seen).
pub fn dominant(m: &Mix, by_count: bool) -> Option<Kind> {
    let (i, v) = m.iter().enumerate().map(|(i, (b, f))| (i, if by_count { *f } else { *b })).max_by_key(|x| x.1)?;
    (v > 0).then_some(KINDS[i])
}

/// Mixes worked out for blocks on screen, by node address. Cleared when
/// the tree changes (a recycle, a new scan).
#[derive(Default)]
pub struct MixCache {
    map: HashMap<usize, Mix>,
}

impl MixCache {
    pub fn get(&mut self, n: &Node) -> Mix {
        let key = n as *const Node as usize;
        if let Some(m) = self.map.get(&key) {
            return *m;
        }
        let m = mix(n, 4, 4000);
        if self.map.len() > 40_000 {
            self.map.clear();
        }
        self.map.insert(key, m);
        m
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, size: u64) -> Node {
        Node { name: name.into(), size, files: 1, ..Node::default() }
    }

    fn dir(name: &str, mut children: Vec<Node>) -> Node {
        children.sort_by(|a, b| b.size.cmp(&a.size));
        Node { name: name.into(), size: children.iter().map(|c| c.size).sum(), files: children.iter().map(|c| c.files).sum(), is_dir: true, children, ..Node::default() }
    }

    fn sample() -> Node {
        dir("root", vec![
            dir("videos", vec![file("a.mp4", 600), file("b.mkv", 200)]),
            dir("docs", vec![file("x.pdf", 50), file("y.txt", 30), file("z.txt", 20)]),
            file("tiny.txt", 1),
        ])
    }

    fn all_open(_: &[String], _: usize, _: bool) -> bool {
        true
    }
    fn none(_: &[String]) -> bool {
        false
    }
    const ALL: Choices<'static> = Choices { open: &all_open, promoted: &none, listed: &none };
    fn opts(vertical: bool, show: usize) -> FlowOpts {
        FlowOpts { show, ..FlowOpts::new(false, vertical) }
    }
    fn no_overlap(f: &Flow) {
        for (i, x) in f.cards.iter().enumerate() {
            for y in &f.cards[i + 1..] {
                assert!(!x.rect.shrink(0.5).intersects(y.rect.shrink(0.5)), "{:?} vs {:?}", x.names, y.names);
            }
        }
    }

    #[test]
    fn across_places_children_in_the_next_column() {
        let t = sample();
        let f = flow(&t, &ALL, &opts(false, 8));
        // root, videos (+2), docs (+3), tiny.txt
        assert_eq!(f.cards.len(), 9);
        let root = &f.cards[0];
        assert_eq!(root.rect.left(), 0.0);
        let v = f.cards.iter().find(|c| c.names == ["videos"]).unwrap();
        assert_eq!((v.depth, v.parent), (1, Some(0)));
        assert!(v.rect.left() > root.rect.right());
        let a = f.cards.iter().find(|c| c.names == ["videos", "a.mp4"]).unwrap();
        assert!(a.rect.left() > v.rect.right());
        // A parent sits centered on its children, and nothing overlaps.
        let kids: Vec<_> = f.cards.iter().filter(|c| c.names.len() == 2 && c.names[0] == "videos").collect();
        let mid = (kids[0].rect.center().y + kids[1].rect.center().y) / 2.0;
        assert!((v.rect.center().y - mid).abs() < 0.01);
        no_overlap(&f);
    }

    #[test]
    fn down_hangs_children_below_and_spreads_columns() {
        let t = sample();
        // Narrow: one column; each child hangs below its parent, indented.
        let f = flow(&t, &ALL, &FlowOpts { width: 300.0, ..opts(true, 8) });
        no_overlap(&f);
        let root = f.cards[0].rect;
        let v = f.cards.iter().find(|c| c.names == ["videos"]).unwrap().rect;
        let a = f.cards.iter().find(|c| c.names == ["videos", "a.mp4"]).unwrap().rect;
        let d = f.cards.iter().find(|c| c.names == ["docs"]).unwrap().rect;
        assert!(v.top() > root.bottom() && v.left() == root.left() + INDENT);
        assert!(a.top() > v.bottom() && a.left() == v.left() + INDENT);
        assert!(d.top() > a.bottom() && d.left() == v.left());
        // Wide: the root's children go side by side.
        let f = flow(&t, &ALL, &FlowOpts { width: 2000.0, ..opts(true, 8) });
        no_overlap(&f);
        let v = f.cards.iter().find(|c| c.names == ["videos"]).unwrap().rect;
        let d = f.cards.iter().find(|c| c.names == ["docs"]).unwrap().rect;
        assert_eq!(v.top(), d.top());
        assert!(d.left() > v.right());
        // Never shrunk: starts at scale 1.
        assert_eq!(start_view(&f, vec2(800.0, 600.0), 0.85).1, 1.0);
    }

    #[test]
    fn biggest_children_then_more_lists_and_promotions() {
        let t = sample();
        let f = flow(&t, &ALL, &opts(false, 1));
        // Each open folder shows its biggest child and a "+K more" card
        // (docs is folded into the root's).
        let more: Vec<_> = f.cards.iter().filter(|c| c.more.is_some()).collect();
        assert_eq!(more.len(), 2);
        let m = more.iter().find(|c| c.names.is_empty()).unwrap().more.as_ref().unwrap();
        assert_eq!((m.count, m.bytes, m.files, m.listed), (2, 101, 4, false));
        assert_eq!(m.rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["docs", "tiny.txt"]);
        // Listed: a taller card with the rows; promoted: a real card.
        let listed = |n: &[String]| n.is_empty();
        let promoted = |n: &[String]| n == ["tiny.txt"];
        let ch = Choices { open: &all_open, promoted: &promoted, listed: &listed };
        let f = flow(&t, &ch, &opts(false, 1));
        let lc = f.cards.iter().find(|c| c.names.is_empty() && c.more.is_some()).unwrap();
        assert!(lc.more.as_ref().unwrap().listed && lc.rect.height() == list_height(1));
        assert!(f.cards.iter().any(|c| c.names == ["tiny.txt"] && c.node.is_some()));
        no_overlap(&f);
        // Only the root open: just its children.
        let f = flow(&t, &Choices { open: &|_: &[String], d: usize, _| d == 0, ..ALL }, &opts(false, 8));
        assert_eq!(f.cards.len(), 4);
        assert!(f.cards.iter().find(|c| c.names == ["videos"]).is_some_and(|c| c.has_kids && !c.open));
        // The cap holds.
        let f = flow(&t, &ALL, &FlowOpts { cap: 3, ..opts(false, 8) });
        assert!(f.cards.len() <= 4 && f.capped);
    }

    #[test]
    fn curved_down_lines_never_cross_other_cards() {
        // Hunt A B4: Curved in Down cut across "+K more" and neighbouring cards.
        let mut kids: Vec<Node> = (0..6).map(|i| dir(&format!("d{i}"), (0..4).map(|k| file(&format!("f{i}-{k}"), 100 + k)).collect())).collect();
        kids.extend((0..300).map(|i| file(&format!("small{i}"), 3)));
        let t = dir("root", kids);
        for width in [300.0, 900.0, 2000.0] {
            let f = flow(&t, &ALL, &FlowOpts { width, ..opts(true, 4) });
            assert!(f.cards.iter().any(|c| c.more.is_some()), "a +K more card is part of the test");
            for (ci, c) in f.cards.iter().enumerate() {
                let Some(pi) = c.parent else { continue };
                let pts = curve_down(f.cards[pi].rect, c.rect);
                assert_eq!(*pts.last().unwrap(), c.rect.left_center());
                for (oi, o) in f.cards.iter().enumerate() {
                    if oi == ci || oi == pi {
                        continue;
                    }
                    let inner = o.rect.shrink(1.0);
                    // Sample each segment finely.
                    for s in pts.windows(2) {
                        for k in 0..=10 {
                            let q = s[0] + (s[1] - s[0]) * (k as f32 / 10.0);
                            assert!(!inner.contains(q), "width {width}: line to {:?} crosses {:?} at {q:?}", c.names, o.names);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bus_routing_is_orthogonal_and_meets_the_cards() {
        let t = sample();
        for vertical in [false, true] {
            for r in [0.0, 8.0] {
                let f = flow(&t, &ALL, &FlowOpts { width: 2000.0, ..opts(vertical, 8) });
                let ws = wires(&f, value(&t, false), r);
                for w in &ws {
                    for p in w.pts.windows(2) {
                        assert!(p[0].x == p[1].x || p[0].y == p[1].y, "diagonal {:?}", w.pts);
                    }
                }
                // Every child gets a tap ending on its left edge, as thick as its share.
                for (i, c) in f.cards.iter().enumerate().skip(1) {
                    let tap = ws.iter().find(|w| w.card == i).unwrap_or_else(|| panic!("no tap for {:?}", c.names));
                    assert_eq!(*tap.pts.last().unwrap(), c.rect.left_center());
                    assert_eq!(tap.width, pipe_width(c.value, value(&t, false), if vertical { PIPE_MAX_V } else { PIPE_MAX }));
                }
            }
        }
        // Rounding keeps the ends and stays near the corner.
        let pts = [pos2(0.0, 0.0), pos2(0.0, 20.0), pos2(30.0, 20.0)];
        let r = rounded(&pts, 8.0);
        assert_eq!((r[0], *r.last().unwrap()), (pts[0], pts[2]));
        assert!(r.len() > 3 && !r.contains(&pts[1]));
        let c = curve(Rect::from_min_size(Pos2::ZERO, vec2(10.0, 10.0)), Rect::from_min_size(pos2(50.0, 40.0), vec2(10.0, 10.0)), false);
        assert_eq!((c[0], c[3]), (pos2(10.0, 5.0), pos2(50.0, 45.0)));
    }

    #[test]
    fn auto_direction_and_room() {
        // A deep, narrow tree fits across; a wide fan-out shows more hanging.
        let deep = dir("r", vec![dir("a", vec![dir("b", vec![dir("c", vec![file("x.txt", 5)])])])]);
        let mk = |t: &Node, v: bool| {
            let b: &'static Node = Box::leak(Box::new(t.clone()));
            flow(b, &ALL, &FlowOpts { width: 1200.0, ..opts(v, 8) })
        };
        let window = vec2(1200.0, 700.0);
        assert!(!pick_vertical(&mk(&deep, false), &mk(&deep, true), window, 0.85, None));
        let wide = dir("r", (0..8).map(|i| dir(&format!("d{i}"), (0..8).map(|j| file(&format!("f{j}.txt"), 10 + j)).collect())).collect());
        assert!(pick_vertical(&mk(&wide, false), &mk(&wide, true), window, 0.85, None));
        // Room: small windows are compact with few levels; big ones get more.
        let small = room(vec2(700.0, 450.0));
        assert!(small.compact && small.base_depth == 1 && small.show >= 4);
        let big = room(vec2(3200.0, 1300.0));
        assert!(!big.compact && big.card_w > CARD_W && big.show >= 15 && big.show <= 20 && big.levels >= 9);
        assert!(open_by_default(&big, false, 5, true) && !open_by_default(&big, false, 5, false) && !open_by_default(&big, true, 5, true));
        assert!(open_by_default(&small, false, 0, false) && !open_by_default(&small, false, 1, false));
    }

    #[test]
    fn mix_and_dominant_type() {
        let t = sample();
        let m = mix(&t, 4, 1000);
        assert_eq!(m[kind_index(Kind::Video)], (800, 2));
        assert_eq!(m[kind_index(Kind::Document)], (101, 4));
        assert_eq!(dominant(&m, false), Some(Kind::Video));
        assert_eq!(dominant(&m, true), Some(Kind::Document));
        // One level only: just tiny.txt is seen.
        assert_eq!(dominant(&mix(&t, 1, 1000), false), Some(Kind::Document));
        assert_eq!(dominant(&[(0, 0); 9], false), None);
        let mut c = MixCache::default();
        assert_eq!(c.get(&t), m);
    }
}
