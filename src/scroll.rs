//! Turn AppKit motion into paced wheel steps for guests with discrete wheels.
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_app_kit::{NSEvent, NSEventPhase};
use objc2_foundation::NSTimer;

const POINTS_PER_NOTCH: f64 = 48.0;
const INTERVAL: f64 = 1.0 / 90.0;
// Bound the tail of a fast fling to five ticks (~56 ms) even during a burst.
const MAX_PENDING: i32 = 5;

type Delivery = Rc<dyn Fn(i32, i32)>;

#[derive(Default)]
pub struct Scroll {
    motion: Cell<Motion>,
    timer: RefCell<Option<Retained<NSTimer>>>,
    delivery: RefCell<Option<Delivery>>,
}

#[derive(Clone, Copy, Default)]
struct Motion {
    x: Axis,
    y: Axis,
    precise: bool,
}

#[derive(Clone, Copy, Default)]
struct Axis {
    rest: f64,
    direction: f64,
    pending: i32,
}

impl Axis {
    fn add(&mut self, delta: f64, precise: bool) {
        if delta == 0.0 {
            return;
        }
        if self.direction != delta.signum() {
            // Start a swipe at half a notch so short gestures and reversals respond
            // quickly. Subsequent steps use the full distance, including momentum.
            self.direction = delta.signum();
            self.rest = if precise { self.direction * 0.5 } else { 0.0 };
            self.pending = 0;
        }
        self.rest += if precise {
            delta / POINTS_PER_NOTCH
        } else if delta.abs() > 1.0 {
            // Keep single clicks intact and soften macOS wheel acceleration.
            self.direction + (delta - self.direction) * 0.5
        } else {
            delta
        };
        self.pending = self.pending.saturating_add(self.rest as i32).clamp(-MAX_PENDING, MAX_PENDING);
        self.rest = self.rest.fract();
    }

    fn take(&mut self) -> i32 {
        let step = self.pending.signum();
        self.pending -= step;
        step
    }
}

impl Motion {
    fn add(&mut self, dx: f64, dy: f64, precise: bool) {
        if self.precise != precise {
            *self = Self { precise, ..Self::default() };
        }
        self.x.add(dx, precise);
        self.y.add(dy, precise);
    }

    fn pending(&self) -> bool {
        self.x.pending != 0 || self.y.pending != 0
    }

    fn take(&mut self) -> (i32, i32) {
        (self.x.take(), self.y.take())
    }
}

impl Scroll {
    pub fn reset(&self) {
        self.motion.set(Motion::default());
        self.stop();
    }

    fn stop(&self) {
        if let Some(timer) = self.timer.take() {
            timer.invalidate();
        }
        self.delivery.take();
    }

    pub fn feed(self: &Rc<Self>, event: &NSEvent, send: impl Fn(i32, i32) + 'static) {
        if event.phase().intersects(NSEventPhase::Cancelled)
            || event.momentumPhase().intersects(NSEventPhase::Cancelled)
        {
            self.reset();
            return;
        }
        let precise = event.hasPreciseScrollingDeltas();
        if event.phase().intersects(NSEventPhase::Began) || self.motion.get().precise != precise {
            self.reset();
        }
        let mut motion = self.motion.get();
        motion.add(event.scrollingDeltaX(), event.scrollingDeltaY(), precise);
        self.motion.set(motion);
        if !motion.pending() {
            self.stop();
            return;
        }
        if self.timer.borrow().is_some() {
            // Use the latest pointer location and modifiers for the remaining steps.
            self.delivery.replace(Some(Rc::new(send)));
            return;
        }

        // A single wheel click needs neither a delay nor a timer.
        let (dx, dy) = motion.take();
        self.motion.set(motion);
        if !motion.pending() {
            send(dx, dy);
            return;
        }
        let send = Rc::new(send);
        self.delivery.replace(Some(send.clone()));
        let scroll = self.clone();
        let block = RcBlock::new(move |_| scroll.tick());
        // Scheduled and invalidated on AppKit's main thread.
        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(INTERVAL, true, &block) };
        self.timer.replace(Some(timer));
        send(dx, dy);
    }

    fn tick(&self) {
        let send = self.delivery.borrow().clone();
        let mut motion = self.motion.get();
        let (dx, dy) = motion.take();
        self.motion.set(motion);
        if !motion.pending() {
            self.stop();
        }
        if let Some(send) = send {
            send(dx, dy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_swipe_then_steady_momentum() {
        let mut m = Motion::default();
        m.add(11.5, -24., true);
        assert_eq!(m.take(), (0, -1));
        m.add(12.5, -47.5, true);
        assert_eq!(m.take(), (1, 0));
        m.add(0., -0.5, true);
        assert_eq!(m.take(), (0, -1));
    }

    #[test]
    fn wheel_preserves_fractions_and_paces_bursts() {
        let mut m = Motion::default();
        m.add(0., 0.25, false);
        assert!(!m.pending());
        m.add(-1., 0.75, false);
        assert_eq!(m.take(), (-1, 1));
        m.add(0., 3., false);
        assert_eq!(m.take(), (0, 1));
        assert_eq!(m.take(), (0, 1));
        assert!(!m.pending());
    }

    #[test]
    fn fling_is_bounded_and_reversal_clears_backlog() {
        let mut m = Motion::default();
        m.add(0., 2000., true);
        assert_eq!(m.y.pending, MAX_PENDING);
        m.add(0., -24., true);
        assert_eq!(m.take(), (0, -1));
        assert!(!m.pending());
    }

    #[test]
    fn focus_loss_discards_pending_delivery_and_fraction() {
        let scroll = Scroll::default();
        let mut m = Motion::default();
        m.add(0., 3.5, false);
        scroll.motion.set(m);
        scroll.delivery.replace(Some(Rc::new(|_, _| panic!("stale scroll"))));
        scroll.reset();
        scroll.tick();
        assert!(!scroll.motion.get().pending());
        assert_eq!(scroll.motion.get().y.rest, 0.);
    }
}
