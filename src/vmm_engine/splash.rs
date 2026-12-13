//! The Ferro splash: the Ferro mark, glowing, over the VM's screen while the guest has shown
//! nothing of its own yet ([`ferro_vmm::display::Screen::splash`]): from power-on, over the
//! firmware's logo, until a boot menu, the OS's own splash or any text appears.
//!
//! The mark is drawn from its geometry (the same shapes as `assets/logo/ferro-mark-dark.svg`)
//! with Core Animation shape layers: its blocks come on one after another, the orange block
//! lights up and pulses, the whole mark glows, and the dashed square keeps moving, as a
//! sign that something is happening.

use std::cell::Cell;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadOnly, msg_send};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView};
use objc2_core_foundation::{CFRetained, CGFloat, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGMutablePath};
use objc2_foundation::{MainThreadMarker, NSArray, NSNumber, NSRect, NSTimer};
use objc2_quartz_core::{
    CABasicAnimation, CACurrentMediaTime, CALayer, CAMediaTiming, CAShapeLayer, CATransform3D, kCAFillModeBackwards,
};

use crate::util::ns_str;

/// The mark's size, in the SVG's units.
const MARK_SIZE: (CGFloat, CGFloat) = (192.0, 328.0);
/// The light blocks' top-left corners, in the order they come on.
const BLOCKS: [(CGFloat, CGFloat); 7] =
    [(0.0, 0.0), (68.0, 0.0), (136.0, 0.0), (0.0, 68.0), (0.0, 136.0), (0.0, 204.0), (0.0, 272.0)];
/// The orange block.
const ACCENT: (CGFloat, CGFloat) = (68.0, 136.0);
/// How long the splash takes to fade out.
const FADE_SECS: f64 = 0.6;

/// A block: a square of `size` with its top-right corner cut off by `cut`, at (`x`, `y`)
/// from the top left of the mark. Layers count y upwards, so it's flipped here.
fn block_path(x: CGFloat, y: CGFloat, size: CGFloat, cut: CGFloat) -> CFRetained<CGMutablePath> {
    let path = CGMutablePath::new();
    let flip = |py: CGFloat| MARK_SIZE.1 - py;
    let none = std::ptr::null();
    // SAFETY: a null transform means none.
    unsafe {
        CGMutablePath::move_to_point(Some(&path), none, x, flip(y));
        CGMutablePath::add_line_to_point(Some(&path), none, x + size - cut, flip(y));
        CGMutablePath::add_line_to_point(Some(&path), none, x + size, flip(y + cut));
        CGMutablePath::add_line_to_point(Some(&path), none, x + size, flip(y + size));
        CGMutablePath::add_line_to_point(Some(&path), none, x, flip(y + size));
    }
    CGMutablePath::close_subpath(Some(&path));
    path
}

fn color(r: u8, g: u8, b: u8, a: CGFloat) -> CFRetained<CGColor> {
    CGColor::new_srgb(r as CGFloat / 255.0, g as CGFloat / 255.0, b as CGFloat / 255.0, a)
}

/// An animation of `key_path` from `from` to `to` over `secs`.
fn animation(key_path: &str, from: f64, to: f64, secs: f64) -> Retained<CABasicAnimation> {
    let a = CABasicAnimation::animationWithKeyPath(Some(&ns_str(key_path)));
    let (from, to) = (NSNumber::new_f64(from), NSNumber::new_f64(to));
    let (from, to): (&AnyObject, &AnyObject) = (&from, &to);
    // SAFETY: NSNumbers are valid values for these numeric key paths.
    unsafe {
        a.setFromValue(Some(from));
        a.setToValue(Some(to));
    }
    a.setDuration(secs);
    a
}

/// The splash view and its layers.
pub struct Splash {
    view: Retained<NSView>,
    mark: Retained<CALayer>,
    blocks: Vec<Retained<CAShapeLayer>>,
    accent: Retained<CAShapeLayer>,
    outline: Retained<CAShapeLayer>,
    /// Whether it's showing, as last asked.
    shown: Cell<bool>,
}

impl Splash {
    /// A splash filling `frame`, showing.
    pub fn new(mtm: MainThreadMarker, frame: NSRect) -> Splash {
        let view = NSView::initWithFrame(NSView::alloc(mtm), frame);
        view.setWantsLayer(true);
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        let root = view.layer().expect("a layer-backed view has a layer");
        root.setBackgroundColor(Some(&color(0, 0, 0, 1.0)));

        let mark = CALayer::new();
        mark.setBounds(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(MARK_SIZE.0, MARK_SIZE.1)));
        // Warm light around the whole mark.
        mark.setShadowColor(Some(&color(0xf0, 0x59, 0x2a, 1.0)));
        mark.setShadowOffset(CGSize::new(0.0, 0.0));
        mark.setShadowRadius(28.0);
        mark.setShadowOpacity(0.35);
        root.addSublayer(&mark);

        let light = color(0xed, 0xe7, 0xdf, 1.0);
        let blocks: Vec<_> = BLOCKS
            .iter()
            .map(|&(x, y)| {
                let layer = CAShapeLayer::new();
                layer.setPath(Some(&block_path(x, y, 56.0, 14.0)));
                layer.setFillColor(Some(&light));
                mark.addSublayer(&layer);
                layer
            })
            .collect();
        let accent = CAShapeLayer::new();
        accent.setPath(Some(&block_path(ACCENT.0, ACCENT.1, 56.0, 14.0)));
        accent.setFillColor(Some(&color(0xf0, 0x59, 0x2a, 1.0)));
        accent.setShadowColor(Some(&color(0xff, 0x7a, 0x3d, 1.0)));
        accent.setShadowOffset(CGSize::new(0.0, 0.0));
        accent.setShadowOpacity(1.0);
        mark.addSublayer(&accent);
        let outline = CAShapeLayer::new();
        outline.setPath(Some(&block_path(137.0, 137.0, 54.0, 13.0)));
        outline.setFillColor(None);
        outline.setStrokeColor(Some(&light));
        outline.setLineWidth(2.0);
        let dashes = NSArray::from_retained_slice(&[NSNumber::new_f64(6.0), NSNumber::new_f64(4.0)]);
        outline.setLineDashPattern(Some(&dashes));
        mark.addSublayer(&outline);

        let splash = Splash { view, mark, blocks, accent, outline, shown: Cell::new(true) };
        splash.layout();
        splash.animate();
        splash
    }

    /// The view, to add above the guest's.
    pub fn view(&self) -> &NSView {
        &self.view
    }

    /// Centre the mark, about a quarter of the view's height tall.
    pub fn layout(&self) {
        let bounds = self.view.bounds();
        let height = (bounds.size.height * 0.24).clamp(96.0, 220.0);
        let scale = height / MARK_SIZE.1;
        self.mark.setPosition(CGPoint::new(bounds.size.width / 2.0, bounds.size.height / 2.0));
        self.mark.setTransform(CATransform3D::new_scale(scale, scale, 1.0));
    }

    /// Start (or restart) the animations: the blocks come on in turn, then the orange block
    /// lights up and pulses, the mark's glow breathes, and the dashed square moves.
    fn animate(&self) {
        let now = CACurrentMediaTime();
        // SAFETY: a valid fill mode constant.
        let backwards = unsafe { kCAFillModeBackwards };
        for (i, block) in self.blocks.iter().enumerate() {
            let on = animation("opacity", 0.0, 1.0, 0.35);
            on.setBeginTime(now + 0.1 + 0.09 * i as f64);
            on.setFillMode(backwards);
            block.addAnimation_forKey(&on, Some(&ns_str("on")));
        }
        let lit = now + 0.1 + 0.09 * self.blocks.len() as f64;
        let on = animation("opacity", 0.0, 1.0, 0.5);
        on.setBeginTime(lit);
        on.setFillMode(backwards);
        self.accent.addAnimation_forKey(&on, Some(&ns_str("on")));
        for (key, from, to) in [("shadowRadius", 4.0, 22.0), ("shadowOpacity", 0.55, 1.0)] {
            let pulse = animation(key, from, to, 1.3);
            pulse.setBeginTime(lit + 0.3);
            pulse.setAutoreverses(true);
            pulse.setRepeatCount(f32::INFINITY);
            self.accent.addAnimation_forKey(&pulse, Some(&ns_str(key)));
        }
        let breathe = animation("shadowOpacity", 0.2, 0.55, 2.2);
        breathe.setAutoreverses(true);
        breathe.setRepeatCount(f32::INFINITY);
        self.mark.addAnimation_forKey(&breathe, Some(&ns_str("breathe")));
        let march = animation("lineDashPhase", 0.0, -10.0, 0.6);
        march.setRepeatCount(f32::INFINITY);
        self.outline.addAnimation_forKey(&march, Some(&ns_str("march")));
    }

    /// Show the splash (`true`), or fade it away.
    pub fn update(&self, wanted: bool) {
        if wanted == self.shown.get() {
            return;
        }
        self.shown.set(wanted);
        if wanted {
            self.view.setAlphaValue(1.0);
            self.view.setHidden(false);
            self.animate();
            return;
        }
        let animator: Retained<NSView> = unsafe { msg_send![&*self.view, animator] };
        animator.setAlphaValue(0.0);
        let view = self.view.clone();
        let block = RcBlock::new(move |_timer| {
            // Hidden, it stops covering the guest's view and its clicks, unless it was shown
            // again meanwhile.
            if view.alphaValue() < 0.01 {
                view.setHidden(true);
            }
        });
        // SAFETY: the block is retained by the timer.
        unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(FADE_SECS + 0.1, false, &block) };
    }
}
