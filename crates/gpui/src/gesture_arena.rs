//! The portable gesture arena `gestures` describes: raw [`TouchEvent`]s in,
//! and the semantic events the rest of gpui already understands out.
//!
//! One finger: a tap is a left click (`MouseDown` then `MouseUp`, the
//! multi-tap count as `click_count`); a drag past the slop is a pan
//! (`ScrollWheelEvent`s in pixels, [`TouchPhase::Started`] through `Ended`,
//! every one at the touch's starting position so the scroll container that
//! was under the finger keeps them); a hold is a long press (a right click,
//! touch's context menu). Two fingers: a pinch (`PinchEvent`s, the scale
//! change between frames) and a pan of the centroid, together. A third finger
//! is ignored, and a finger leaving a pinch ends the sequence: the rest of it
//! does nothing.
//!
//! The arena is per window and knows nothing of elements. `Window` feeds it
//! from `dispatch_event` and dispatches what comes out exactly as it would the
//! platform's own mouse events, so `on_click`, scroll containers and pinch
//! handlers work untouched. The long press needs a timer, which is the
//! window's: it arms one when a touch begins (`Recognized::arm_long_press`)
//! and calls [`TouchRecognizer::long_press_due`] when it fires.

use std::time::Instant;

use crate::{
    GestureTuning, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PinchEvent, Pixels, PlatformInput, Point, ScrollDelta, ScrollWheelEvent, TouchEvent, TouchId,
    TouchPhase,
};

struct Contact {
    id: TouchId,
    start: Point<Pixels>,
    last: Point<Pixels>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gesture {
    /// No finger down.
    Idle,
    /// One finger, still within the slop: a tap or a long press to be.
    Pending,
    Pan,
    LongPress,
    Pinch,
    /// Over before every finger lifted (one left a pinch): the rest of the
    /// sequence is ignored.
    Done,
}

/// What one touch event turned into.
#[derive(Default)]
pub(crate) struct Recognized {
    /// To dispatch, in order.
    pub events: Vec<PlatformInput>,
    /// Arm the long-press timer; when it fires, `long_press_due` with this
    /// generation (a later gesture makes it a no-op).
    pub arm_long_press: Option<u64>,
}

pub(crate) struct TouchRecognizer {
    pub(crate) tuning: GestureTuning,
    contacts: Vec<Contact>,
    gesture: Gesture,
    /// Bumped whenever the gesture changes.
    generation: u64,
    /// The last tap: when, where, and how many in a row so far.
    last_tap: Option<(Instant, Point<Pixels>, usize)>,
    /// A pinch's last centroid and finger distance, and where it began (the
    /// position its events carry).
    pinch: Option<(Point<Pixels>, f32)>,
    pinch_origin: Point<Pixels>,
}

impl TouchRecognizer {
    pub(crate) fn new(tuning: GestureTuning) -> Self {
        Self {
            tuning,
            contacts: Vec::new(),
            gesture: Gesture::Idle,
            generation: 0,
            last_tap: None,
            pinch: None,
            pinch_origin: Point::default(),
        }
    }

    fn set(&mut self, gesture: Gesture) {
        self.gesture = gesture;
        self.generation += 1;
    }

    /// Centroid and distance of the first two fingers.
    fn two_fingers(&self) -> (Point<Pixels>, f32) {
        let (a, b) = (self.contacts[0].last, self.contacts[1].last);
        let centroid = Point::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
        (centroid, distance(a, b))
    }

    /// Feed one raw touch event.
    pub(crate) fn feed(&mut self, event: &TouchEvent, now: Instant, modifiers: Modifiers) -> Recognized {
        let mut out = Recognized::default();
        match event.phase {
            TouchPhase::Started => self.began(event, modifiers, &mut out),
            TouchPhase::Moved => self.moved(event, modifiers, &mut out),
            TouchPhase::Ended => self.ended(event, now, modifiers, false, &mut out),
            TouchPhase::Cancelled => self.ended(event, now, modifiers, true, &mut out),
            TouchPhase::MomentumStarted | TouchPhase::MomentumMoved | TouchPhase::MomentumEnded => {}
        }
        out
    }

    fn began(&mut self, event: &TouchEvent, modifiers: Modifiers, out: &mut Recognized) {
        if self.contacts.iter().any(|c| c.id == event.id) {
            return;
        }
        self.contacts.push(Contact { id: event.id, start: event.position, last: event.position });
        match (self.gesture, self.contacts.len()) {
            (Gesture::Idle, _) => {
                self.set(Gesture::Pending);
                // Hover and the hit test move to the finger before anything
                // is pressed, as they would under a mouse.
                out.events.push(mouse_move(event.position, modifiers));
                out.arm_long_press = Some(self.generation);
            }
            (Gesture::Pending | Gesture::Pan, 2) => {
                if self.gesture == Gesture::Pan {
                    out.events.push(scroll(self.contacts[0].start, Point::default(), TouchPhase::Ended, modifiers));
                }
                let (centroid, span) = self.two_fingers();
                self.pinch = Some((centroid, span));
                self.pinch_origin = centroid;
                self.set(Gesture::Pinch);
                out.events.push(mouse_move(centroid, modifiers));
                out.events.push(pinch(centroid, 0.0, TouchPhase::Started, modifiers));
                out.events.push(scroll(centroid, Point::default(), TouchPhase::Started, modifiers));
            }
            _ => {}
        }
    }

    fn moved(&mut self, event: &TouchEvent, modifiers: Modifiers, out: &mut Recognized) {
        let Some(i) = self.contacts.iter().position(|c| c.id == event.id) else { return };
        let previous = self.contacts[i].last;
        self.contacts[i].last = event.position;
        match self.gesture {
            Gesture::Pending if i == 0 => {
                let start = self.contacts[0].start;
                if distance(start, event.position) > f32::from(self.tuning.touch_slop) {
                    self.set(Gesture::Pan);
                    out.events.push(scroll(start, event.position - start, TouchPhase::Started, modifiers));
                }
            }
            Gesture::Pan if i == 0 => {
                out.events.push(scroll(self.contacts[0].start, event.position - previous, TouchPhase::Moved, modifiers));
            }
            Gesture::Pinch if i < 2 => {
                let (centroid, span) = self.two_fingers();
                let (last_centroid, last_span) = self.pinch.unwrap_or((centroid, span));
                self.pinch = Some((centroid, span));
                let scale = if last_span > 0.0 { span / last_span - 1.0 } else { 0.0 };
                out.events.push(pinch(self.pinch_origin, scale, TouchPhase::Moved, modifiers));
                out.events.push(scroll(self.pinch_origin, centroid - last_centroid, TouchPhase::Moved, modifiers));
            }
            _ => {}
        }
    }

    fn ended(&mut self, event: &TouchEvent, now: Instant, modifiers: Modifiers, cancelled: bool, out: &mut Recognized) {
        let Some(i) = self.contacts.iter().position(|c| c.id == event.id) else { return };
        let contact = self.contacts.remove(i);
        match self.gesture {
            Gesture::Pending if i == 0 => {
                if !cancelled {
                    let count = match self.last_tap {
                        Some((when, at, n))
                            if now.duration_since(when) <= self.tuning.multi_tap_interval
                                && distance(at, contact.start) <= f32::from(self.tuning.multi_tap_slop) =>
                        {
                            n + 1
                        }
                        _ => 1,
                    };
                    self.last_tap = Some((now, contact.start, count));
                    out.events.push(click(MouseButton::Left, contact.start, count, modifiers));
                }
            }
            Gesture::Pan if i == 0 => {
                out.events.push(scroll(contact.start, Point::default(), TouchPhase::Ended, modifiers));
            }
            Gesture::Pinch if i < 2 => {
                out.events.push(pinch(self.pinch_origin, 0.0, TouchPhase::Ended, modifiers));
                out.events.push(scroll(self.pinch_origin, Point::default(), TouchPhase::Ended, modifiers));
                self.pinch = None;
            }
            _ => {
                // A finger the gesture never counted, or a sequence already
                // over: nothing more until every finger has lifted.
                if !self.contacts.is_empty() {
                    return;
                }
            }
        }
        self.set(if self.contacts.is_empty() { Gesture::Idle } else { Gesture::Done });
    }

    /// The long-press timer fired for `generation`: if that touch is still a
    /// held, unmoved finger, it is a long press, surfaced as a right click.
    pub(crate) fn long_press_due(&mut self, generation: u64, modifiers: Modifiers) -> Vec<PlatformInput> {
        if generation != self.generation || self.gesture != Gesture::Pending {
            return Vec::new();
        }
        let Some(contact) = self.contacts.first() else { return Vec::new() };
        let position = contact.last;
        self.set(Gesture::LongPress);
        vec![click(MouseButton::Right, position, 1, modifiers)]
    }
}

fn distance(a: Point<Pixels>, b: Point<Pixels>) -> f32 {
    let d = a - b;
    (f32::from(d.x).powi(2) + f32::from(d.y).powi(2)).sqrt()
}

fn mouse_move(position: Point<Pixels>, modifiers: Modifiers) -> PlatformInput {
    PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: None, modifiers })
}

/// A press and its release, as one dispatch sequence (`click` returns the
/// press; `Window` follows each `MouseDown` here with its `MouseUp`).
fn click(button: MouseButton, position: Point<Pixels>, click_count: usize, modifiers: Modifiers) -> PlatformInput {
    PlatformInput::MouseDown(MouseDownEvent { button, position, modifiers, click_count, first_mouse: false })
}

/// The release that completes a synthesized press.
pub(crate) fn release(down: &MouseDownEvent) -> PlatformInput {
    PlatformInput::MouseUp(MouseUpEvent {
        button: down.button,
        position: down.position,
        modifiers: down.modifiers,
        click_count: down.click_count,
    })
}

fn scroll(position: Point<Pixels>, delta: Point<Pixels>, touch_phase: TouchPhase, modifiers: Modifiers) -> PlatformInput {
    PlatformInput::ScrollWheel(ScrollWheelEvent { position, delta: ScrollDelta::Pixels(delta), modifiers, touch_phase })
}

fn pinch(position: Point<Pixels>, delta: f32, phase: TouchPhase, modifiers: Modifiers) -> PlatformInput {
    PlatformInput::Pinch(PinchEvent { position, delta, modifiers, phase })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::px;
    use std::time::Duration;

    fn touch(id: u64, phase: TouchPhase, x: f32, y: f32) -> TouchEvent {
        TouchEvent { id: TouchId(id), phase, position: Point::new(px(x), px(y)), force: None }
    }

    fn kinds(events: &[PlatformInput]) -> Vec<&'static str> {
        events
            .iter()
            .map(|e| match e {
                PlatformInput::MouseMove(_) => "move",
                PlatformInput::MouseDown(d) if d.button == MouseButton::Left => "down",
                PlatformInput::MouseDown(_) => "down-right",
                PlatformInput::MouseUp(_) => "up",
                PlatformInput::ScrollWheel(s) => match s.touch_phase {
                    TouchPhase::Started => "scroll-start",
                    TouchPhase::Moved => "scroll",
                    _ => "scroll-end",
                },
                PlatformInput::Pinch(p) => match p.phase {
                    TouchPhase::Started => "pinch-start",
                    TouchPhase::Moved => "pinch",
                    _ => "pinch-end",
                },
                _ => "other",
            })
            .collect()
    }

    #[test]
    fn a_tap_is_a_click_and_two_are_a_double_click() {
        let mut arena = TouchRecognizer::new(GestureTuning::default());
        let m = Modifiers::default();
        let t0 = Instant::now();
        let r = arena.feed(&touch(1, TouchPhase::Started, 10., 10.), t0, m);
        assert_eq!(kinds(&r.events), ["move"]);
        assert!(r.arm_long_press.is_some());
        let r = arena.feed(&touch(1, TouchPhase::Moved, 12., 11.), t0, m);
        assert!(r.events.is_empty(), "within the slop, nothing yet");
        let r = arena.feed(&touch(1, TouchPhase::Ended, 12., 11.), t0 + Duration::from_millis(80), m);
        assert_eq!(kinds(&r.events), ["down"]);
        let PlatformInput::MouseDown(down) = &r.events[0] else { unreachable!() };
        assert_eq!(down.click_count, 1);

        arena.feed(&touch(2, TouchPhase::Started, 11., 10.), t0 + Duration::from_millis(200), m);
        let r = arena.feed(&touch(2, TouchPhase::Ended, 11., 10.), t0 + Duration::from_millis(260), m);
        let PlatformInput::MouseDown(down) = &r.events[0] else { unreachable!() };
        assert_eq!(down.click_count, 2);
    }

    #[test]
    fn a_drag_past_the_slop_pans_at_its_starting_point() {
        let mut arena = TouchRecognizer::new(GestureTuning::default());
        let m = Modifiers::default();
        let t0 = Instant::now();
        arena.feed(&touch(1, TouchPhase::Started, 100., 100.), t0, m);
        let r = arena.feed(&touch(1, TouchPhase::Moved, 100., 120.), t0, m);
        assert_eq!(kinds(&r.events), ["scroll-start"]);
        let r = arena.feed(&touch(1, TouchPhase::Moved, 100., 130.), t0, m);
        let PlatformInput::ScrollWheel(s) = &r.events[0] else { unreachable!() };
        assert_eq!(s.position, Point::new(px(100.), px(100.)), "hit-tested where the finger landed");
        let ScrollDelta::Pixels(d) = s.delta else { unreachable!() };
        assert_eq!(d.y, px(10.));
        let r = arena.feed(&touch(1, TouchPhase::Ended, 100., 130.), t0, m);
        assert_eq!(kinds(&r.events), ["scroll-end"]);
        // No click came of it, and a stale long-press timer does nothing.
        assert!(arena.long_press_due(1, m).is_empty());
    }

    #[test]
    fn a_hold_is_a_right_click_once() {
        let mut arena = TouchRecognizer::new(GestureTuning::default());
        let m = Modifiers::default();
        let t0 = Instant::now();
        let r = arena.feed(&touch(1, TouchPhase::Started, 5., 5.), t0, m);
        let generation = r.arm_long_press.unwrap();
        assert_eq!(kinds(&arena.long_press_due(generation, m)), ["down-right"]);
        assert!(arena.long_press_due(generation, m).is_empty());
        let r = arena.feed(&touch(1, TouchPhase::Ended, 5., 5.), t0 + Duration::from_secs(1), m);
        assert!(r.events.is_empty(), "the lift after a long press is not a tap");
    }

    #[test]
    fn two_fingers_pinch_and_pan_together() {
        let mut arena = TouchRecognizer::new(GestureTuning::default());
        let m = Modifiers::default();
        let t0 = Instant::now();
        arena.feed(&touch(1, TouchPhase::Started, 100., 100.), t0, m);
        let r = arena.feed(&touch(2, TouchPhase::Started, 200., 100.), t0, m);
        assert_eq!(kinds(&r.events), ["move", "pinch-start", "scroll-start"]);
        let r = arena.feed(&touch(2, TouchPhase::Moved, 300., 100.), t0, m);
        assert_eq!(kinds(&r.events), ["pinch", "scroll"]);
        let PlatformInput::Pinch(p) = &r.events[0] else { unreachable!() };
        assert!((p.delta - 1.0).abs() < 1e-5, "the span doubled: +100%");
        let r = arena.feed(&touch(1, TouchPhase::Ended, 100., 100.), t0, m);
        assert_eq!(kinds(&r.events), ["pinch-end", "scroll-end"]);
        let r = arena.feed(&touch(2, TouchPhase::Moved, 320., 100.), t0, m);
        assert!(r.events.is_empty(), "the finger left behind does nothing");
        arena.feed(&touch(2, TouchPhase::Ended, 320., 100.), t0, m);
        let r = arena.feed(&touch(3, TouchPhase::Started, 1., 1.), t0, m);
        assert_eq!(kinds(&r.events), ["move"], "and the next touch starts clean");
    }
}
