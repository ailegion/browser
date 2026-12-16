//! Scroll containers in the tab (roadmap 4a (4s), block 3): the page and
//! every element with `overflow` `auto`, `scroll` or `hidden` keep a
//! scroll offset here; wheel, keys, scrollbars, selection drags and
//! middle-click autoscroll move them the way Chrome does, and focus, find,
//! fragments and the caret are brought into view through every scroll
//! container above them.
//!
//! The offsets are the tab's: the layout tree is given them
//! (`LayoutEngine::layout_with_scrolls`) and moves a scroller's content
//! without a relayout (`LayoutTree::set_scroll_offset`); the page's offset
//! is applied by the painter and told to the tree for sticky boxes.

use std::time::{Duration, Instant};

use browser_dom::{Document, NodeId};
use browser_ipc_types::{Cursor, TabToShell};
use browser_layout::{LayoutTree, Rect, ScrollInfo, ScrollbarGeometry, ScrollbarPart};
use browser_style::{ComputedLpAuto, OverscrollBehavior, Sides};

use super::{LINE_SCROLL, TabState, is_focusable};

/// What a scroll acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ScrollTarget {
    Page,
    Element(NodeId),
}

/// A wheel gesture stays with the scroller it started on while its events
/// come closer together than this (Chrome's scroll latching, as recalled).
pub(super) const WHEEL_LATCH: Duration = Duration::from_millis(500);
/// A held scrollbar button or track repeats after this, then at the
/// shorter interval (Blink's autoscroll timer delays).
const REPEAT_INITIAL: Duration = Duration::from_millis(250);
const REPEAT: Duration = Duration::from_millis(50);
/// A thumb drag snaps back to where it started when the pointer strays
/// further than this many bar thicknesses from the bar (Blink's
/// off-side multiplier).
const SNAP_BACK_MULTIPLIER: f32 = 8.0;
/// An overlay scrollbar stays whole this long after its box was last
/// scrolled or the pointer last moved in it, then fades out over
/// `BAR_FADE` (our own timing: no specification gives one).
const BAR_HOLD: Duration = Duration::from_millis(1000);
const BAR_FADE: Duration = Duration::from_millis(250);
/// Middle-click autoscroll (Blink's `AutoscrollController`, as recalled):
/// nothing within this radius of the press, then a speed in px/ms of
/// `multiplier × distance^exponent` toward the pointer.
const PAN_RADIUS: f32 = 15.0;
const PAN_EXPONENT: f32 = 2.2;
const PAN_MULTIPLIER: f32 = 0.000008;
const PAN_TICK: Duration = Duration::from_millis(16);
/// A selection drag held outside a scroller scrolls it a step at each of
/// these intervals (the page's existing autoscroll).
const AUTOSCROLL_TICK: Duration = Duration::from_millis(50);

/// A wheel gesture latched to a target.
#[derive(Debug, Clone, Copy)]
pub(super) struct Latch {
    pub target: ScrollTarget,
    pub at: Instant,
}

/// A scrollbar thumb being dragged.
#[derive(Debug, Clone, Copy)]
pub(super) struct ScrollDrag {
    pub target: ScrollTarget,
    pub vertical: bool,
    /// Where in the thumb it was grabbed, along the bar.
    pub grab: f32,
    /// The bar position when the drag began, to snap back to.
    pub origin: f32,
    /// Where the pointer went since the thumb last moved. A move only
    /// records it; the thumb follows at the next frame, once per frame
    /// as a held track steps and a scroll animation moves, not once per
    /// mouse move.
    pub pointer: Option<(f32, f32)>,
    /// When the thumb may move next.
    pub next: Instant,
}

/// The interval a dragged thumb follows the pointer at (the frame
/// interval the scroll animations step at).
const DRAG_TICK: Duration = Duration::from_millis(16);

/// A scrollbar button or track being held: it steps again when due.
#[derive(Debug, Clone, Copy)]
pub(super) struct BarRepeat {
    pub target: ScrollTarget,
    pub vertical: bool,
    pub part: ScrollbarPart,
    pub next: Instant,
}

/// Middle-click autoscroll in progress.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pan {
    /// Where the middle button went down, in viewport coordinates.
    pub origin: (f32, f32),
    /// The node under the press: the scroll chain starts there.
    pub start: Option<NodeId>,
    /// The button is still held; released without moving, the mode stays
    /// on until the next press, key or wheel.
    pub pressed: bool,
    /// The pointer left the dead zone while the button was held.
    pub moved: bool,
    pub last: Instant,
    pub pointer: (f32, f32),
}

/// Why a scroll animates: the duration rule of Chrome's
/// `ScrollOffsetAnimationCurve` (as recalled, in 1/60 s ticks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AnimationKind {
    /// A wheel: 12 ticks for deltas up to 120 px, down to 6 ticks at
    /// 480 px and beyond.
    Wheel,
    /// Keys, scrollbar buttons and track: 9 ticks.
    Constant,
    /// A programmatic smooth scroll: the square root of the distance in
    /// pixels, as ticks.
    Programmatic,
}

/// A scroll in flight toward `to` (CSS Overflow 3 §3.4 / CSSOM View's
/// smooth scrolling and Chrome's animated user scrolls): an ease-in-out
/// curve over `duration` from `from`, its first slope carrying the speed
/// a retarget found the previous animation at.
#[derive(Debug, Clone, Copy)]
pub(super) struct ScrollAnimation {
    pub from: (f32, f32),
    pub to: (f32, f32),
    pub start: Instant,
    pub duration: Duration,
    /// The cubic Bézier control points, ease-in-out unless retargeted.
    pub curve: (f32, f32, f32, f32),
    pub user: bool,
}

/// The frame interval the animations step at.
const ANIMATION_TICK: Duration = Duration::from_millis(16);
const EASE_IN_OUT: (f32, f32, f32, f32) = (0.42, 0.0, 0.58, 1.0);

impl ScrollAnimation {
    fn progress(&self, now: Instant) -> f32 {
        if self.duration.is_zero() {
            return 1.0;
        }
        (now.duration_since(self.start).as_secs_f32() / self.duration.as_secs_f32()).clamp(0.0, 1.0)
    }

    fn eased(&self, p: f32) -> f32 {
        cubic_bezier(self.curve, p)
    }

    pub fn position(&self, now: Instant) -> (f32, f32) {
        let e = self.eased(self.progress(now));
        (self.from.0 + (self.to.0 - self.from.0) * e, self.from.1 + (self.to.1 - self.from.1) * e)
    }

    /// The speed along the path in px/s at `now`.
    fn velocity(&self, now: Instant) -> f32 {
        let p = self.progress(now);
        let d = 1.0e-3;
        let (a, b) = (self.eased((p - d).max(0.0)), self.eased((p + d).min(1.0)));
        let dp = ((p + d).min(1.0) - (p - d).max(0.0)).max(1.0e-6);
        let slope = (b - a) / dp;
        let distance = ((self.to.0 - self.from.0).powi(2) + (self.to.1 - self.from.1).powi(2)).sqrt();
        slope * distance / self.duration.as_secs_f32().max(1.0e-3)
    }

    pub fn done(&self, now: Instant) -> bool {
        self.progress(now) >= 1.0
    }
}

/// The duration for a scroll of `distance` px per `kind`.
fn animation_duration(kind: AnimationKind, distance: f32) -> Duration {
    let ticks = match kind {
        AnimationKind::Wheel => {
            if distance <= 120.0 {
                12.0
            } else if distance >= 480.0 {
                6.0
            } else {
                12.0 - 6.0 * (distance - 120.0) / 360.0
            }
        }
        AnimationKind::Constant => 9.0,
        AnimationKind::Programmatic => distance.abs().sqrt(),
    };
    Duration::from_secs_f32(ticks / 60.0)
}

/// Ease-in-out whose first control point gives the curve an initial
/// slope (Chrome's `EaseInOutWithInitialSlope`, as recalled): the speed
/// an interrupted animation had carries into the new one.
fn ease_in_out_with_slope(slope: f32) -> (f32, f32, f32, f32) {
    let slope = slope.clamp(0.0, 1000.0);
    let (mut x1, mut y1) = (EASE_IN_OUT.0, EASE_IN_OUT.0 * slope);
    if y1 > 1.0 {
        y1 = 1.0;
        x1 = 1.0 / slope;
    }
    (x1, y1, EASE_IN_OUT.2, EASE_IN_OUT.3)
}

/// `y` of the cubic Bézier through (0,0), (x1,y1), (x2,y2), (1,1) at `x`
/// (CSS Easing 1 §2.4), solved by bisection.
pub(super) fn cubic_bezier((x1, y1, x2, y2): (f32, f32, f32, f32), x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let at = |t: f32, a: f32, b: f32| 3.0 * (1.0 - t).powi(2) * t * a + 3.0 * (1.0 - t) * t * t * b + t * t * t;
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..40 {
        let mid = (lo + hi) / 2.0;
        if at(mid, x1, x2) < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    at((lo + hi) / 2.0, y1, y2)
}

/// How a rectangle is brought into a scrollport.
#[derive(Debug, Clone, Copy)]
pub(super) enum Reveal {
    /// Scroll the least that puts it inside, with this much room around
    /// it; nothing when it already is.
    Nearest(f32),
    /// Its top at the scrollport's top (fragment navigation).
    Start,
    /// A third of the way down, and across, when it is not fully inside
    /// (find in page).
    Third,
}

/// A scrolling key.
#[derive(Debug, Clone, Copy)]
pub(super) enum KeyScroll {
    Line(f32, f32),
    /// A page down (`1.0`) or up (`-1.0`).
    Page(f32),
    Home,
    End,
}

/// Blink's page step: seven eighths of the scrollport, or all of it but
/// 40px, whichever is more.
pub(super) fn page_step(length: f32) -> f32 {
    (length * 0.875).max(length - 40.0).max(1.0)
}

/// The viewport scroll (`dx`, `dy`) that brings `rect` into `port` per
/// `how`; both in the same coordinates.
fn reveal_delta(how: Reveal, rect: Rect, port: Rect) -> (f32, f32) {
    let axis = |lo: f32, hi: f32, port_lo: f32, port_hi: f32| -> f32 {
        match how {
            Reveal::Nearest(m) => {
                let mut d = 0.0;
                if hi + m > port_hi {
                    d = hi + m - port_hi;
                }
                if lo - m < port_lo {
                    d = lo - m - port_lo;
                }
                d
            }
            Reveal::Start => lo - port_lo,
            Reveal::Third => {
                if lo < port_lo || hi > port_hi {
                    lo - port_lo - (port_hi - port_lo) / 3.0
                } else {
                    0.0
                }
            }
        }
    };
    let dy = axis(rect.y, rect.bottom(), port.y, port.bottom());
    let dx = match how {
        Reveal::Start => 0.0,
        _ => axis(rect.x, rect.right(), port.x, port.right()),
    };
    (dx, dy)
}

/// The smallest rectangle around every fragment of an element (its own
/// boxes, or its content's for an inline element), in page coordinates,
/// as they show (through the transforms above them).
pub(super) fn element_rect(tree: &LayoutTree, doc: &Document, node: NodeId) -> Option<Rect> {
    let spaces = tree.spaces();
    let mut out: Option<Rect> = None;
    tree.root.walk(&mut |f| {
        // The layout may still name nodes a script freed.
        let Some(n) = f.node.filter(|&n| doc.contains(n)) else { return };
        let mut cur = Some(n);
        let inside = loop {
            match cur {
                Some(c) if c == node => break true,
                Some(c) => cur = doc.parent(c),
                None => break false,
            }
        };
        if inside && f.rect.width > 0.0 && f.rect.height > 0.0 {
            let space = spaces.get(&n).copied().unwrap_or(browser_layout::Space::ROOT);
            let r = tree.shown_rect(&space, &f.rect);
            out = Some(out.map_or(r, |o| o.union(&r)));
        }
    });
    out
}

impl TabState {
    /// The scroll state of a target, the page's with its current offset.
    pub(super) fn scroll_info(&self, target: ScrollTarget) -> Option<ScrollInfo> {
        let tree = self.layout.as_ref()?;
        match target {
            ScrollTarget::Page => {
                let mut info = tree.viewport.clone();
                info.offset = (self.scroll_x, self.scroll_y);
                Some(info)
            }
            ScrollTarget::Element(n) => tree.scroller(n).cloned(),
        }
    }

    fn target_exists(&self, target: ScrollTarget) -> bool {
        match target {
            ScrollTarget::Page => self.layout.is_some(),
            ScrollTarget::Element(n) => self.layout.as_ref().is_some_and(|t| t.scroller(n).is_some()),
        }
    }

    /// Scroll a target to `want`, clamped to its range. A `user` scroll
    /// leaves an axis whose `overflow` is `hidden` alone (scripts, focus
    /// and the like may move it). True when the offset changed.
    pub(super) fn set_scroll(&mut self, target: ScrollTarget, want: (f32, f32), user: bool) -> bool {
        let Some(tree) = self.layout.as_mut() else { return false };
        // Whether the scroll moves boxes in the tree: a scroller's
        // content does; the page's only moves its sticky boxes.
        let moves_boxes = match target {
            ScrollTarget::Page => tree.has_sticky,
            ScrollTarget::Element(_) => true,
        };
        let changed = match target {
            ScrollTarget::Page => {
                let info = &tree.viewport;
                let (ux, uy) = info.user_scrollable();
                let want = (
                    if user && !ux { self.scroll_x } else { want.0 },
                    if user && !uy { self.scroll_y } else { want.1 },
                );
                let new = info.clamp(want);
                let changed = new != (self.scroll_x, self.scroll_y);
                self.scroll_x = new.0;
                self.scroll_y = new.1;
                tree.set_page_scroll(new);
                changed
            }
            ScrollTarget::Element(n) => {
                let Some(info) = tree.scroller(n) else { return false };
                let (ux, uy) = info.user_scrollable();
                let old = info.offset;
                let want = (if user && !ux { old.0 } else { want.0 }, if user && !uy { old.1 } else { want.1 });
                let Some(new) = tree.set_scroll_offset(n, want) else { return false };
                self.scrolls.insert(n, new);
                new != old
            }
        };
        if changed {
            self.needs_paint = true;
            self.hover_dirty = true;
            self.show_bars(target);
            // Boxes moved in the tree: what scripts read of it is found
            // again.
            self.view_rects_stale |= moves_boxes;
            if !self.pending_scroll_targets.contains(&target) {
                self.pending_scroll_targets.push(target);
            }
        }
        changed
    }

    /// Whether a user gesture still holds a scroll: a thumb drag, a held
    /// button or track, middle-click autoscroll, a selection drag past an
    /// edge, or a wheel gesture whose latch has not run out. `scrollend`
    /// waits for it to end.
    pub(super) fn scroll_gesture_active(&self) -> bool {
        self.scroll_drag.is_some()
            || self.bar_repeat.is_some()
            || self.pan.is_some()
            || self.autoscroll.is_some()
            || self.wheel_latch.is_some_and(|l| Instant::now().duration_since(l.at) < WHEEL_LATCH)
    }

    /// When a `scrollend` owed to a wheel gesture becomes due.
    pub(super) fn scrollend_wake(&self) -> Option<Instant> {
        if self.scrollend_pending.is_empty() {
            return None;
        }
        self.wheel_latch.map(|l| l.at + WHEEL_LATCH)
    }

    pub(super) fn scroll_by(&mut self, target: ScrollTarget, dx: f32, dy: f32, user: bool) -> bool {
        let Some(info) = self.scroll_info(target) else { return false };
        self.set_scroll(target, (info.offset.0 + dx, info.offset.1 + dy), user)
    }

    // ----- animated scrolls -----

    /// Whether the box of `target` asks for smooth programmatic scrolling
    /// (`scroll-behavior: smooth`; the root element's for the viewport).
    pub(super) fn smooth_behavior(&self, target: ScrollTarget) -> bool {
        let node = match target {
            ScrollTarget::Page => self.doc.as_ref().and_then(|d| d.document_element()),
            ScrollTarget::Element(n) => Some(n),
        };
        node.and_then(|n| self.styles.get(n))
            .is_some_and(|s| s.scroll_behavior == browser_style::ScrollBehavior::Smooth)
    }

    /// Animate `target` to `to` (clamped), a `user` scroll leaving its
    /// `hidden` axes alone. A running animation of the target is retargeted
    /// from where it is, keeping its speed; a programmatic one in the way
    /// of a user scroll is dropped and the delta taken from the current
    /// position.
    pub(super) fn animate_scroll(&mut self, target: ScrollTarget, to: (f32, f32), user: bool, kind: AnimationKind) {
        let Some(info) = self.scroll_info(target) else { return };
        let (ux, uy) = info.user_scrollable();
        let to = info.clamp((if user && !ux { info.offset.0 } else { to.0 }, if user && !uy { info.offset.1 } else { to.1 }));
        let now = Instant::now();
        let current = self.scroll_animations.get(&target).copied();
        let (from, slope) = match current {
            Some(a) if a.user == user && !a.done(now) => {
                let position = a.position(now);
                let distance = ((to.0 - position.0).powi(2) + (to.1 - position.1).powi(2)).sqrt();
                let duration = animation_duration(kind, distance).as_secs_f32();
                let slope = if distance > 0.0 { a.velocity(now) * duration / distance } else { 0.0 };
                (position, slope)
            }
            _ => (info.offset, 0.0),
        };
        if from == to {
            self.scroll_animations.remove(&target);
            return;
        }
        let distance = ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt();
        self.scroll_animations.insert(
            target,
            ScrollAnimation {
                from,
                to,
                start: now,
                duration: animation_duration(kind, distance),
                curve: if slope > 0.0 { ease_in_out_with_slope(slope) } else { EASE_IN_OUT },
                user,
            },
        );
        // The animation's own first step: content moves from this frame.
        self.set_scroll(target, from, user);
    }

    /// Animate by a delta from the animation's target when one runs
    /// (deltas accumulate, as Chrome's wheel ticks do), else from the
    /// current offset.
    pub(super) fn animate_scroll_by(&mut self, target: ScrollTarget, dx: f32, dy: f32, user: bool, kind: AnimationKind) {
        let now = Instant::now();
        let base = match self.scroll_animations.get(&target) {
            Some(a) if a.user == user && !a.done(now) => a.to,
            _ => match self.scroll_info(target) {
                Some(i) => i.offset,
                None => return,
            },
        };
        self.animate_scroll(target, (base.0 + dx, base.1 + dy), user, kind);
    }

    /// Stop an animation where it is (a drag, a pan, an instant scroll
    /// took over).
    pub(super) fn cancel_scroll_animation(&mut self, target: ScrollTarget) {
        self.scroll_animations.remove(&target);
    }

    pub(super) fn animating(&self, target: ScrollTarget) -> bool {
        self.scroll_animations.contains_key(&target)
    }

    /// Step every animation to `now`; finished ones end.
    pub(super) fn scroll_animations_tick(&mut self, now: Instant) {
        let targets: Vec<ScrollTarget> = self.scroll_animations.keys().copied().collect();
        for t in targets {
            let Some(a) = self.scroll_animations.get(&t).copied() else { continue };
            if !self.target_exists(t) {
                self.scroll_animations.remove(&t);
                continue;
            }
            // The last step lands exactly on the target.
            let done = a.done(now);
            let position = if done { a.to } else { a.position(now) };
            self.set_scroll(t, position, a.user);
            if done {
                self.scroll_animations.remove(&t);
            }
        }
    }

    pub(super) fn scroll_animation_wake(&self) -> Option<Instant> {
        (!self.scroll_animations.is_empty()).then(|| Instant::now() + ANIMATION_TICK)
    }

    /// Let every animation reach its end now (tests).
    #[cfg(test)]
    pub(super) fn finish_scroll_animations(&mut self) {
        let targets: Vec<(ScrollTarget, ScrollAnimation)> = self.scroll_animations.drain().collect();
        for (t, a) in targets {
            self.set_scroll(t, a.to, a.user);
        }
    }

    /// A user scroll by a delta: animated as Chrome animates wheel and
    /// key scrolls.
    pub(super) fn user_scroll_by(&mut self, target: ScrollTarget, dx: f32, dy: f32, kind: AnimationKind) {
        self.animate_scroll_by(target, dx, dy, true, kind);
    }

    /// A programmatic scroll to `to`: smooth when `smooth` says so, else
    /// at once (dropping any animation of the target).
    pub(super) fn programmatic_scroll(&mut self, target: ScrollTarget, to: (f32, f32), smooth: bool) {
        if smooth {
            self.animate_scroll(target, to, false, AnimationKind::Programmatic);
        } else {
            self.cancel_scroll_animation(target);
            self.set_scroll(target, to, false);
        }
    }

    /// Bring the page's offset back into range after a layout.
    pub(super) fn clamp_scroll(&mut self) {
        if self.layout.is_none() {
            self.scroll_x = 0.0;
            self.scroll_y = 0.0;
            return;
        }
        self.set_scroll(ScrollTarget::Page, (self.scroll_x, self.scroll_y), false);
    }

    /// The scroll containers from `from` outward (`from` itself first when
    /// it is one), then the page.
    pub(super) fn scroll_chain(&self, from: Option<NodeId>) -> Vec<ScrollTarget> {
        let mut out = Vec::new();
        if let (Some(doc), Some(tree)) = (&self.doc, &self.layout) {
            let mut cur = from.filter(|&n| doc.contains(n));
            while let Some(n) = cur {
                if tree.scroller(n).is_some() {
                    out.push(ScrollTarget::Element(n));
                }
                cur = doc.parent(n);
            }
        }
        out.push(ScrollTarget::Page);
        out
    }

    /// The target a user scroll by `(dx, dy)` from `from` goes to: the
    /// first scroll container up the chain that can move that way (scroll
    /// chaining), stopped by an `overscroll-behavior` other than `auto`
    /// on the axis of the larger delta.
    pub(super) fn chain_target(&self, from: Option<NodeId>, dx: f32, dy: f32) -> Option<ScrollTarget> {
        let vertical = dy.abs() >= dx.abs();
        for t in self.scroll_chain(from) {
            let Some(info) = self.scroll_info(t) else { continue };
            if info.can_scroll_by(dx, dy) {
                return Some(t);
            }
            if let ScrollTarget::Element(n) = t
                && let Some(s) = self.styles.get(n)
            {
                let behavior = if vertical { s.overscroll_behavior_y } else { s.overscroll_behavior_x };
                if behavior != OverscrollBehavior::Auto {
                    return None;
                }
            }
        }
        None
    }

    /// A wheel scroll at the pointer: latched to the gesture's target
    /// while the events keep coming, else to the first scroller up from
    /// the pointer that can take it.
    pub(super) fn wheel_scroll(&mut self, dx: f32, dy: f32) {
        self.stop_pan();
        let now = Instant::now();
        let latched = self
            .wheel_latch
            .filter(|l| now.duration_since(l.at) < WHEEL_LATCH && self.target_exists(l.target))
            .map(|l| l.target);
        let target = latched.or_else(|| {
            let from = self.mouse.and_then(|(x, y)| self.hit_node(x, y));
            self.chain_target(from, dx, dy)
        });
        match target {
            Some(t) => {
                self.wheel_latch = Some(Latch { target: t, at: now });
                self.user_scroll_by(t, dx, dy, AnimationKind::Wheel);
            }
            None => self.wheel_latch = None,
        }
    }

    /// A scrolling key: it goes to the first scroller up from the focused
    /// element (or from the last primary press when nothing is focused)
    /// that can move that way, then the page.
    pub(super) fn keyboard_scroll(&mut self, key: KeyScroll) {
        self.stop_pan();
        let from = self.focus.or(self.press_scroll_start);
        for t in self.scroll_chain(from) {
            let Some(info) = self.scroll_info(t) else { continue };
            let (dx, dy) = match key {
                KeyScroll::Line(x, y) => (x, y),
                KeyScroll::Page(dir) => (0.0, dir * page_step(info.scrollport.height)),
                KeyScroll::Home => (0.0, -1.0e9),
                KeyScroll::End => (0.0, 1.0e9),
            };
            // With an animation running toward an end, the key still goes
            // to this scroller (it adds to the target).
            if info.can_scroll_by(dx, dy) || self.animating(t) {
                self.user_scroll_by(t, dx, dy, AnimationKind::Constant);
                return;
            }
        }
    }

    /// Whether a scroller with no focusable content is in the Tab order
    /// (Chrome's keyboard-focusable scrollers): it scrolls in some axis
    /// and nothing inside it takes focus.
    pub(super) fn keyboard_focusable_scroller(&self, n: NodeId) -> bool {
        let (Some(doc), Some(tree)) = (&self.doc, &self.layout) else { return false };
        let Some(info) = tree.scroller(n) else { return false };
        let (ux, uy) = info.user_scrollable();
        let (ox, oy) = info.overflows();
        if !((ux && ox) || (uy && oy)) {
            return false;
        }
        !doc.descendants(n).any(|d| is_focusable(doc, d))
    }

    // ----- scrollbars -----

    /// The scrollbar under a viewport point and the part hit: the page's
    /// bars, which lie over everything, else those of the scroll
    /// container there. The geometry is in page coordinates for an
    /// element's bar, viewport coordinates for the page's (the same at
    /// the viewport box).
    ///
    /// An overlay bar lies over the content and is there for the pointer
    /// only while it shows (`bar_opacity`); the innermost scroll container
    /// at the point whose shown bar is under it takes it.
    pub(super) fn scrollbar_at(&self, x: f32, y: f32) -> Option<(ScrollTarget, ScrollbarGeometry, ScrollbarPart)> {
        let tree = self.layout.as_ref()?;
        let now = Instant::now();
        let page = self.scroll_info(ScrollTarget::Page)?;
        if !page.overlay || self.bar_opacity(ScrollTarget::Page, now) > 0.0 {
            for g in [page.vertical_scrollbar(), page.horizontal_scrollbar()].into_iter().flatten() {
                if let Some(part) = g.hit(x, y) {
                    return Some((ScrollTarget::Page, g, part));
                }
            }
        }
        if page.corner().is_some_and(|c| c.contains(x, y)) {
            return None;
        }
        let (px, py) = (x + self.scroll_x, y + self.scroll_y);
        let node = tree.hit_test(px, py)?;
        if !page.overlay {
            let info = tree.scroller(node)?;
            if !info.padding_box.contains(px, py) || info.scrollport.contains(px, py) {
                return None;
            }
            for g in [info.vertical_scrollbar(), info.horizontal_scrollbar()].into_iter().flatten() {
                if let Some(part) = g.hit(px, py) {
                    return Some((ScrollTarget::Element(node), g, part));
                }
            }
            return None;
        }
        for target in self.scroll_chain(Some(node)) {
            let ScrollTarget::Element(n) = target else { continue };
            if self.bar_opacity(target, now) <= 0.0 {
                continue;
            }
            let Some(info) = tree.scroller(n) else { continue };
            for g in [info.vertical_scrollbar(), info.horizontal_scrollbar()].into_iter().flatten() {
                if let Some(part) = g.hit(px, py) {
                    return Some((target, g, part));
                }
            }
        }
        None
    }

    // ----- overlay scrollbars: when they show -----

    /// A target with overlay bars was scrolled, or the pointer moved in
    /// it: its bars show from now.
    pub(super) fn show_bars(&mut self, target: ScrollTarget) {
        let Some(info) = self.scroll_info(target) else { return };
        if !info.overlay || !(info.vertical_bar || info.horizontal_bar) {
            return;
        }
        let now = Instant::now();
        // A bar hidden or fading comes back whole.
        if !self.bars_shown.get(&target).is_some_and(|t| now.duration_since(*t) <= BAR_HOLD) {
            self.needs_paint = true;
        }
        self.bars_shown.insert(target, now);
    }

    /// Whether the pointer is on a target's bar or holds it: the bar
    /// stays as it is.
    fn bar_held(&self, target: ScrollTarget) -> bool {
        self.bar_hover.is_some_and(|(t, _, _)| t == target)
            || self.bar_pressed.is_some_and(|(t, _, _)| t == target)
            || self.scroll_drag.is_some_and(|d| d.target == target)
            || self.bar_repeat.is_some_and(|r| r.target == target)
    }

    /// How much of a target's overlay bars shows: all of them while held
    /// and for `BAR_HOLD` after the last scroll or pointer move, then
    /// less over `BAR_FADE`, then nothing.
    pub(super) fn bar_opacity(&self, target: ScrollTarget, now: Instant) -> f32 {
        let Some(last) = self.bars_shown.get(&target) else { return 0.0 };
        if self.bar_held(target) {
            return 1.0;
        }
        let since = now.saturating_duration_since(*last);
        if since <= BAR_HOLD {
            1.0
        } else {
            (1.0 - (since - BAR_HOLD).as_secs_f32() / BAR_FADE.as_secs_f32()).max(0.0)
        }
    }

    /// When a shown bar next changes: it starts to fade, or its fade
    /// draws its next frame.
    pub(super) fn bars_shown_wake(&self) -> Option<Instant> {
        let now = Instant::now();
        self.bars_shown
            .iter()
            .filter(|(t, _)| !self.bar_held(**t))
            .map(|(_, last)| if now < *last + BAR_HOLD { *last + BAR_HOLD } else { now + ANIMATION_TICK })
            .min()
    }

    /// Draw the fading bars again; the ones faded out are gone.
    pub(super) fn bars_shown_tick(&mut self, now: Instant) {
        let fading: Vec<(ScrollTarget, bool)> = self
            .bars_shown
            .iter()
            .filter(|(t, last)| !self.bar_held(**t) && now >= **last + BAR_HOLD)
            .map(|(t, last)| (*t, now >= *last + BAR_HOLD + BAR_FADE))
            .collect();
        for (target, gone) in fading {
            self.needs_paint = true;
            if gone {
                self.bars_shown.remove(&target);
            }
        }
    }

    /// Whether a viewport point is on a scrollbar or a corner, the page's
    /// or an element's: no page mouse events reach there.
    pub(super) fn over_scrollbar_area(&self, x: f32, y: f32) -> bool {
        if self.scrollbar_at(x, y).is_some() {
            return true;
        }
        let Some(tree) = self.layout.as_ref() else { return false };
        if tree.viewport.corner().is_some_and(|c| c.contains(x, y)) {
            return true;
        }
        let (px, py) = (x + self.scroll_x, y + self.scroll_y);
        tree.hit_test(px, py)
            .and_then(|n| tree.scroller(n))
            .is_some_and(|i| i.padding_box.contains(px, py) && !i.scrollport.contains(px, py))
    }

    /// Whether a viewport point is on the page's own scrollbars, which
    /// cover the page: nothing under them is hovered.
    pub(super) fn over_page_scrollbar(&self, x: f32, y: f32) -> bool {
        let Some(tree) = self.layout.as_ref() else { return false };
        let v = &tree.viewport;
        // Hidden overlay bars cover nothing.
        if v.overlay && self.bar_opacity(ScrollTarget::Page, Instant::now()) <= 0.0 {
            return false;
        }
        [v.vertical_track(), v.horizontal_track(), v.corner()]
            .into_iter()
            .flatten()
            .any(|r| r.contains(x, y))
    }

    /// The pointer's position along a bar's axis in the bar's coordinates.
    fn along_bar(&self, target: ScrollTarget, vertical: bool, x: f32, y: f32) -> (f32, f32, f32) {
        let (px, py) = match target {
            ScrollTarget::Page => (x, y),
            ScrollTarget::Element(_) => (x + self.scroll_x, y + self.scroll_y),
        };
        (if vertical { py } else { px }, px, py)
    }

    /// A primary press on a scrollbar: the thumb starts a drag, a button a
    /// line step, the track a page step (Shift: a jump to the pointer),
    /// buttons and track repeating while held. True when a scrollbar or
    /// corner took the press.
    pub(super) fn scrollbar_mouse_down(&mut self, x: f32, y: f32, shift: bool) -> bool {
        let Some((target, g, part)) = self.scrollbar_at(x, y) else {
            return self.over_scrollbar_area(x, y);
        };
        self.stop_pan();
        let (along, _, _) = self.along_bar(target, g.vertical, x, y);
        match part {
            ScrollbarPart::Thumb => {
                self.cancel_scroll_animation(target);
                let thumb = g.thumb_rect();
                let start = if g.vertical { thumb.y } else { thumb.x };
                self.scroll_drag = Some(ScrollDrag {
                    target,
                    vertical: g.vertical,
                    grab: along - start,
                    origin: g.position,
                    pointer: None,
                    next: Instant::now(),
                });
            }
            ScrollbarPart::TrackBefore | ScrollbarPart::TrackAfter if shift => {
                let position = g.position_for_thumb_centre(along);
                self.set_bar_position(target, g.vertical, position);
            }
            _ => {
                self.bar_step(target, g.vertical, part);
                self.bar_repeat = Some(BarRepeat {
                    target,
                    vertical: g.vertical,
                    part,
                    next: Instant::now() + REPEAT_INITIAL,
                });
            }
        }
        self.bar_pressed = Some((target, g.vertical, part));
        self.needs_paint = true;
        true
    }

    /// A line step for a button, a page step for the track.
    fn bar_step(&mut self, target: ScrollTarget, vertical: bool, part: ScrollbarPart) {
        let Some(info) = self.scroll_info(target) else { return };
        let length = if vertical { info.scrollport.height } else { info.scrollport.width };
        let d = match part {
            ScrollbarPart::ButtonStart => -LINE_SCROLL,
            ScrollbarPart::ButtonEnd => LINE_SCROLL,
            ScrollbarPart::TrackBefore => -page_step(length),
            ScrollbarPart::TrackAfter => page_step(length),
            ScrollbarPart::Thumb => 0.0,
        };
        if vertical {
            self.user_scroll_by(target, 0.0, d, AnimationKind::Constant);
        } else {
            self.user_scroll_by(target, d, 0.0, AnimationKind::Constant);
        }
    }

    /// Scroll so a bar's thumb is at `position` along it, at once.
    fn set_bar_position(&mut self, target: ScrollTarget, vertical: bool, position: f32) {
        self.cancel_scroll_animation(target);
        let Some(info) = self.scroll_info(target) else { return };
        let want = if vertical {
            (info.offset.0, position)
        } else {
            (info.offset_for_horizontal_position(position), info.offset.1)
        };
        self.set_scroll(target, want, true);
    }

    /// The pointer moved during a thumb drag: it is recorded, and the
    /// thumb follows at the next frame (`scroll_drag_tick`). True when a
    /// drag is on.
    pub(super) fn scrollbar_mouse_move(&mut self, x: f32, y: f32) -> bool {
        let Some(drag) = self.scroll_drag.as_mut() else { return false };
        drag.pointer = Some((x, y));
        true
    }

    /// A thumb drag's frame: the thumb moves to the pointer's latest
    /// position when one is waiting and the frame is due.
    pub(super) fn scroll_drag_tick(&mut self, now: Instant) {
        let Some(drag) = self.scroll_drag else { return };
        if drag.pointer.is_none() || now < drag.next {
            return;
        }
        self.apply_scroll_drag();
        if let Some(d) = &mut self.scroll_drag {
            d.next = now + DRAG_TICK;
        }
    }

    /// When a thumb drag's next frame is due, while the pointer has moved.
    pub(super) fn scroll_drag_wake(&self) -> Option<Instant> {
        self.scroll_drag.filter(|d| d.pointer.is_some()).map(|d| d.next)
    }

    /// Move a dragged thumb to the pointer's waiting position: along the
    /// bar, or back to where the drag began when the pointer is far off
    /// the bar.
    fn apply_scroll_drag(&mut self) {
        let Some(drag) = self.scroll_drag.as_mut() else { return };
        let Some((x, y)) = drag.pointer.take() else { return };
        let drag = *drag;
        let Some(info) = self.scroll_info(drag.target) else { return };
        let geometry = if drag.vertical { info.vertical_scrollbar() } else { info.horizontal_scrollbar() };
        let Some(g) = geometry else { return };
        let (along, px, py) = self.along_bar(drag.target, drag.vertical, x, y);
        let position = if g.distance_across(px, py) > SNAP_BACK_MULTIPLIER * g.thickness {
            drag.origin
        } else {
            g.position_for_thumb_start(along - drag.grab)
        };
        self.set_bar_position(drag.target, drag.vertical, position);
    }

    /// Let a dragged thumb reach the pointer now (tests).
    #[cfg(test)]
    pub(super) fn finish_scroll_drag(&mut self) {
        self.apply_scroll_drag();
    }

    /// The button went up: a drag or a held button or track ends. True
    /// when one was on. A drag ends where the pointer last was.
    pub(super) fn scrollbar_mouse_up(&mut self) -> bool {
        self.apply_scroll_drag();
        let had = self.scroll_drag.is_some() || self.bar_repeat.is_some() || self.bar_pressed.is_some();
        // A bar let go stays for its hold from now.
        if let Some((target, _, _)) = self.bar_pressed {
            self.show_bars(target);
        }
        self.scroll_drag = None;
        self.bar_repeat = None;
        self.bar_pressed = None;
        if had {
            self.needs_paint = true;
            self.hover_dirty = true;
        }
        had
    }

    /// A held button or track steps again when due; a held track waits
    /// while the thumb has reached the pointer.
    pub(super) fn bar_repeat_tick(&mut self, now: Instant) {
        let Some(r) = self.bar_repeat else { return };
        if now < r.next {
            return;
        }
        let next = BarRepeat { next: now + REPEAT, ..r };
        if matches!(r.part, ScrollbarPart::TrackBefore | ScrollbarPart::TrackAfter) {
            let still_there = self
                .mouse
                .and_then(|(x, y)| self.scrollbar_at(x, y))
                .is_some_and(|(t, g, p)| t == r.target && g.vertical == r.vertical && p == r.part);
            if !still_there {
                self.bar_repeat = Some(next);
                return;
            }
        }
        self.bar_step(r.target, r.vertical, r.part);
        self.bar_repeat = Some(next);
    }

    /// Keep the scrollbar hover highlight current for the pointer.
    ///
    /// The pointer moving in a scroll container (and in the page) shows
    /// its overlay bars, so a bar is there before the pointer reaches it.
    pub(super) fn update_bar_hover(&mut self) {
        if let Some((x, y)) = self.mouse
            && self.layout.as_ref().is_some_and(|t| t.viewport.overlay)
        {
            let under = self.layout.as_ref().and_then(|t| t.hit_test(x + self.scroll_x, y + self.scroll_y));
            for target in self.scroll_chain(under) {
                self.show_bars(target);
            }
        }
        let hover = self
            .mouse
            .and_then(|(x, y)| self.scrollbar_at(x, y))
            .map(|(t, g, p)| (t, g.vertical, p));
        if hover != self.bar_hover {
            // A bar the pointer left stays for its hold from now.
            if let Some((target, _, _)) = self.bar_hover {
                self.show_bars(target);
            }
            self.bar_hover = hover;
            self.needs_paint = true;
        }
    }

    // ----- selection autoscroll -----

    /// Whether a selection drag with the pointer at a viewport point would
    /// scroll something: the pointer is outside the scrollport of a
    /// scroller above the selection's anchor that can move toward it, or
    /// outside the viewport with a page that can.
    pub(super) fn autoscroll_wanted(&self, x: f32, y: f32) -> bool {
        self.autoscroll_target(x, y).is_some()
    }

    fn autoscroll_target(&self, x: f32, y: f32) -> Option<(ScrollTarget, f32, f32)> {
        let anchor = self.select_anchor?;
        let (px, py) = (x + self.scroll_x, y + self.scroll_y);
        for t in self.scroll_chain(Some(anchor.node)) {
            let Some(info) = self.scroll_info(t) else { continue };
            let port = match t {
                ScrollTarget::Page => info.scrollport.translate(self.scroll_x, self.scroll_y),
                ScrollTarget::Element(_) => info.scrollport,
            };
            let over = |p: f32, lo: f32, hi: f32| if p < lo { p - lo } else if p > hi { p - hi } else { 0.0 };
            let (ox, oy) = (over(px, port.x, port.right()), over(py, port.y, port.bottom()));
            if ox == 0.0 && oy == 0.0 {
                // Inside this scroller's port, so inside every one above it.
                return None;
            }
            let (dx, dy) = ((ox * 0.25).clamp(-60.0, 60.0), (oy * 0.25).clamp(-60.0, 60.0));
            if info.can_scroll_by(dx, dy) {
                return Some((t, dx, dy));
            }
        }
        None
    }

    /// One step of scrolling toward a pointer held outside a scroller
    /// during a selection drag. Returns when the next step is due.
    pub(super) fn autoscroll_step(&mut self) -> Option<Instant> {
        let (x, y) = self.mouse?;
        self.select_anchor?;
        let (target, dx, dy) = self.autoscroll_target(x, y)?;
        self.cancel_scroll_animation(target);
        if self.scroll_by(target, dx, dy, true) {
            self.extend_selection_to(x, y);
        }
        Some(Instant::now() + AUTOSCROLL_TICK)
    }

    // ----- middle-click autoscroll -----

    /// A middle press not on a link starts autoscroll when something up
    /// from the press can scroll at all. True when it did.
    pub(super) fn start_pan(&mut self, x: f32, y: f32, start: Option<NodeId>) -> bool {
        let any = self.scroll_chain(start).into_iter().any(|t| {
            self.scroll_info(t).is_some_and(|i| {
                let (ux, uy) = i.user_scrollable();
                let (ox, oy) = i.overflows();
                (ux && ox) || (uy && oy)
            })
        });
        if !any {
            return false;
        }
        self.pan = Some(Pan {
            origin: (x, y),
            start,
            pressed: true,
            moved: false,
            last: Instant::now(),
            pointer: (x, y),
        });
        self.set_cursor(Cursor::AllScroll);
        true
    }

    pub(super) fn pan_move(&mut self, x: f32, y: f32) {
        if let Some(p) = &mut self.pan {
            p.pointer = (x, y);
            if (x - p.origin.0).abs() > PAN_RADIUS || (y - p.origin.1).abs() > PAN_RADIUS {
                p.moved = true;
            }
        }
    }

    /// The middle button went up: a press-and-drag ends the autoscroll, a
    /// click leaves the mode on.
    pub(super) fn pan_release(&mut self) {
        let moved = match &mut self.pan {
            Some(p) => {
                p.pressed = false;
                p.moved
            }
            None => return,
        };
        if moved {
            self.stop_pan();
        }
    }

    pub(super) fn stop_pan(&mut self) {
        if self.pan.take().is_some() {
            self.hover_dirty = true;
            self.set_cursor(Cursor::Default);
        }
    }

    /// Scroll for the time since the last tick at the speed the pointer's
    /// distance from the press gives, toward the pointer.
    pub(super) fn pan_tick(&mut self, now: Instant) {
        let Some(p) = self.pan.as_mut() else { return };
        if now < p.last + PAN_TICK {
            return;
        }
        let ms = now.duration_since(p.last).as_secs_f32() * 1000.0;
        p.last = now;
        let speed = |d: f32| {
            if d.abs() <= PAN_RADIUS {
                0.0
            } else {
                d.signum() * PAN_MULTIPLIER * d.abs().powf(PAN_EXPONENT)
            }
        };
        let (dx, dy) = (speed(p.pointer.0 - p.origin.0) * ms, speed(p.pointer.1 - p.origin.1) * ms);
        let start = p.start;
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        if let Some(t) = self.chain_target(start, dx, dy) {
            self.cancel_scroll_animation(t);
            self.scroll_by(t, dx, dy, true);
        }
    }

    pub(super) fn pan_next_wake(&self) -> Option<Instant> {
        self.pan.as_ref().map(|p| p.last + PAN_TICK)
    }

    pub(super) fn set_cursor(&mut self, cursor: Cursor) {
        if cursor != self.cursor {
            self.cursor = cursor;
            self.send(TabToShell::Cursor(cursor));
        }
    }

    // ----- into view -----

    /// Bring a rectangle of `node` into view through every scroll
    /// container above it, innermost first, then the page: each is
    /// scrolled per `how` so the rectangle (as `rect_of` finds it in the
    /// tree after the scrollers below were moved, grown by the element's
    /// `scroll-margin` when `with_margin`) is inside its scrollport inset
    /// by its `scroll-padding` (the root element's for the page). Hidden
    /// scrollers move too, as for any programmatic scroll.
    pub(super) fn reveal(
        &mut self,
        node: NodeId,
        rect_of: &dyn Fn(&LayoutTree, &Document) -> Option<Rect>,
        how: Reveal,
        with_margin: bool,
        smooth_allowed: bool,
    ) {
        let margin = if with_margin {
            self.styles.get(node).map(|s| s.scroll_margin).unwrap_or(Sides::all(0.0))
        } else {
            Sides::all(0.0)
        };
        let parent = self.doc.as_ref().and_then(|d| d.parent(node));
        // What the scrollers below, still animating toward their targets,
        // will have moved the rectangle by.
        let mut pending = (0.0f32, 0.0f32);
        for t in self.scroll_chain(parent) {
            let rect = {
                let (Some(tree), Some(doc)) = (&self.layout, &self.doc) else { return };
                let Some(r) = rect_of(tree, doc) else { return };
                Rect::new(
                    r.x - margin.left - pending.0,
                    r.y - margin.top - pending.1,
                    r.width + margin.left + margin.right,
                    r.height + margin.top + margin.bottom,
                )
            };
            let Some(info) = self.scroll_info(t) else { continue };
            let port = match t {
                ScrollTarget::Page => info.scrollport.translate(self.scroll_x, self.scroll_y),
                ScrollTarget::Element(_) => info.scrollport,
            };
            let padding_source = match t {
                ScrollTarget::Page => self.doc.as_ref().and_then(|d| d.document_element()),
                ScrollTarget::Element(n) => Some(n),
            };
            let sp = padding_source
                .and_then(|n| self.styles.get(n))
                .map(|s| s.scroll_padding)
                .unwrap_or(Sides::all(ComputedLpAuto::Auto));
            let resolve = |v: ComputedLpAuto, basis: f32| v.resolve(basis).unwrap_or(0.0);
            let port = port.inset(
                resolve(sp.top, port.height),
                resolve(sp.right, port.width),
                resolve(sp.bottom, port.height),
                resolve(sp.left, port.width),
            );
            let (dx, dy) = reveal_delta(how, rect, port);
            if dx != 0.0 || dy != 0.0 {
                let to = (info.offset.0 + dx, info.offset.1 + dy);
                let smooth = smooth_allowed && self.smooth_behavior(t);
                self.programmatic_scroll(t, to, smooth);
                if smooth && let Some(after) = self.scroll_info(t) {
                    // Instant scrolls moved the rectangle in the tree;
                    // the animated part is still to come.
                    let target = after.clamp(to);
                    pending.0 += target.0 - after.offset.0;
                    pending.1 += target.1 - after.offset.1;
                }
            }
        }
    }

    /// After a layout: the element offsets are what the tree applied
    /// (clamped; gone for elements that are no longer scroll containers)
    /// and the page's is clamped.
    pub(super) fn sync_scrolls_after_layout(&mut self) {
        if let Some(tree) = &self.layout {
            self.scrolls = tree
                .scrollers
                .iter()
                .filter(|(_, i)| i.offset != (0.0, 0.0))
                .map(|(n, i)| (*n, i.offset))
                .collect();
        }
        self.clamp_scroll();
        if let Some(l) = self.wheel_latch
            && !self.target_exists(l.target)
        {
            self.wheel_latch = None;
        }
    }
}
