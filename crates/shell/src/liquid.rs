//! The pour: while the second pane comes out of the capsule the two are one body of liquid.
//!
//! The outline is not animated, it is computed: the two rounded rectangles each give the space a
//! pull that fades with distance, the pulls add up, and the glass is drawn where they are strong
//! enough together. The neck between them is thin because the two pulls barely add up there, and it
//! breaks by itself when the pane has all but its size — nothing is drawn to look like a neck and
//! nothing on the clock decides when it goes.
//!
//! The outline reaches the glass as a mask picture: white where the liquid is, see-through where it
//! is not, one frame at a time. The rim of that picture is soft in proportion to how steeply the
//! pull falls off, which is what keeps the edge a clean line instead of a stair.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use smooth_compose::effect::Effect;
use smooth_compose::glass::ui_color;
use smooth_compose::outline::{Body, Box2};
use smooth_compose::{Backdrop, Bitmap, Gfx, GlassStyle, Layer, Shape};
use smooth_core::color::Palette;
use smooth_core::Rect;
use smooth_motion::Spring;
use windows::core::*;
use windows::Graphics::Effects::IGraphicsEffectSource;
use windows::UI::Composition::*;
use windows_numerics::{Vector2, Vector3};

/// Every number the pour is made of. The settings page writes them; these are what it starts from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pour {
    /// From the first bulge to the pane resting on its own.
    pub span: Duration,
    /// And back in: the same body drawn the other way, at a pace of its own.
    pub back: Duration,
    /// The pane grows first and travels after, on slow springs that go a little past their size.
    pub grow_omega: f32,
    pub grow_zeta: f32,
    pub travel_omega: f32,
    pub travel_zeta: f32,
    /// Where it starts: a bulge on the capsule's edge, this share of the pane's height, sunk this
    /// far into the capsule.
    pub bud: f32,
    pub sunk: f32,
    /// How far the pull reaches between the two, as a share of the gap they come to rest with. The
    /// neck holds while the gap is under twice this, so it lets go as the pane arrives rather than
    /// on a clock.
    pub neck: f32,
    /// The recoil of both mouths after the break, and how long it takes to die away.
    pub recoil: f32,
    pub recoil_for: Duration,
    /// How long the drawn outline hands back to the glass once the pane is home, so the rim comes
    /// back rather than appears.
    pub settle: Duration,
    /// How finely the edge is traced, in physical pixels. Smaller is smoother and slower.
    pub step: f32,
}

pub const POUR: Pour = Pour {
    span: Duration::from_millis(1200),
    back: Duration::from_millis(1200),
    grow_omega: 5.2,
    grow_zeta: 0.76,
    travel_omega: 3.0,
    travel_zeta: 0.80,
    bud: 0.5,
    sunk: 0.52,
    neck: 0.40,
    recoil: 1.0,
    recoil_for: Duration::from_millis(240),
    settle: Duration::from_millis(320),
    step: 2.0,
};

impl Pour {
    /// What the settings say, in the units the pour works in. Everything is clamped here as well,
    /// so a stray number can only make it dull, never broken.
    pub fn of(c: &smooth_core::config::Pour) -> Pour {
        let span = (c.span as f32).clamp(300.0, 4000.0);
        Pour {
            span: Duration::from_secs_f32(span / 1000.0),
            back: Duration::from_secs_f32(span * c.back.clamp(0.25, 3.0) / 1000.0),
            // The share of the gap the pull reaches across: the thicker, the later it parts.
            neck: c.thick.clamp(0.05, 0.95),
            recoil: c.recoil.clamp(0.0, 3.0),
            ..POUR
        }
    }
}

/// One body of liquid, drawn in place of the bodies of the two pieces of glass.
pub struct Liquid {
    gfx: Rc<Gfx>,
    /// The numbers this run was started with, kept for every frame it lasts.
    pour: Pour,
    /// The outline as a picture, painted on every frame and used to cut the glass out of the screen.
    mask: Layer,
    /// The pull, sampled for the frame being drawn.
    field: RefCell<Vec<f32>>,
    pub root: ContainerVisual,
    /// The capsule, and the pane where it will rest, in physical pixels.
    cap: Box2,
    pane: Box2,
    bud: Box2,
    /// The area the edge can reach into.
    bounds: (f32, f32, f32, f32),
    reach: f32,
    /// Whether the two are one body still, and when they last let go of each other.
    talk: Cell<bool>,
    let_go: Cell<f32>,
    start: Instant,
    back: bool,
    scale: f32,
}

impl Liquid {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gfx: &Rc<Gfx>,
        style: &GlassStyle,
        palette: &Palette,
        scale: f32,
        overlay: (f32, f32),
        pill: Shape,
        pane: Shape,
        back: bool,
        pour: Pour,
    ) -> Result<Liquid> {
        let c = &gfx.compositor;
        let k = scale.max(0.5);
        let cap = Box2::at(pill.rect.x, pill.rect.y, pill.rect.w, pill.rect.h, pill.radius);
        let rest = Box2::at(pane.rect.x, pane.rect.y, pane.rect.w, pane.rect.h, pane.radius);
        // Where it starts: a bulge on the capsule's edge, more than half of it inside.
        let d = (rest.h.1 * 2.0 * pour.bud).max(8.0 * k).min(rest.h.1 * 2.0);
        let bud = Box2::new((cap.right() - d * pour.sunk, cap.c.1), (d / 2.0, d / 2.0), d / 2.0);
        // How far the pull reaches: a share of the gap the two come to rest with, so the neck is
        // still there when the pane is nearly home and is gone once it is.
        let gap = (rest.c.0 - rest.h.0 - cap.right()).max(1.0);
        let reach = (gap * pour.neck).max(2.0 * k);
        let pad = reach.max(6.0 * k) + pour.recoil * k + 6.0 * k;
        let minx = (cap.c.0 - cap.h.0).min(bud.c.0 - bud.h.0).min(rest.c.0 - rest.h.0);
        let maxx = cap.right().max(rest.c.0 + rest.h.0);
        let miny = (cap.c.1 - cap.h.1).min(rest.c.1 - rest.h.1);
        let maxy = (cap.c.1 + cap.h.1).max(rest.c.1 + rest.h.1);
        let bounds = (minx - pad, miny - pad, maxx - minx + pad * 2.0, maxy - miny + pad * 2.0);

        let mask = gfx.layer()?;
        let root = c.CreateContainerVisual()?;
        root.SetSize(Vector2 { X: overlay.0, Y: overlay.1 })?;
        let at = Vector3 { X: bounds.0, Y: bounds.1, Z: 0.0 };
        let size = Vector2 { X: bounds.2.ceil(), Y: bounds.3.ceil() };

        // What shows through the liquid: what is behind it, and the tint over that.
        let behind: CompositionBrush = match &style.backdrop {
            Backdrop::Live => match c.CreateHostBackdropBrush() {
                Ok(raw) => {
                    // Raw blur washes colours out; put some life back.
                    let src = CompositionEffectSourceParameter::Create(h!("behind"))?;
                    let fx = Effect::saturation(src.cast::<IGraphicsEffectSource>()?, if palette.dark { 1.55 } else { 1.35 });
                    let brush = c.CreateEffectFactory(&fx)?.CreateBrush()?;
                    brush.SetSourceParameter(h!("behind"), &raw)?;
                    brush.cast()?
                }
                Err(_) => c.CreateColorBrushWithColor(ui_color(palette.solid))?.cast()?,
            },
            Backdrop::Wallpaper(b) => b.cast()?,
            Backdrop::Solid => c.CreateColorBrushWithColor(ui_color(palette.solid))?.cast()?,
        };
        let g = c.CreateLinearGradientBrush()?;
        g.SetStartPoint(Vector2 { X: 0.0, Y: 0.0 })?;
        g.SetEndPoint(Vector2 { X: 0.0, Y: 1.0 })?;
        g.ColorStops()?.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.0, ui_color(palette.tint.0))?)?;
        g.ColorStops()?.Append(&c.CreateColorGradientStopWithOffsetAndColor(1.0, ui_color(palette.tint.1))?)?;
        let cut: CompositionBrush = mask.brush().cast()?;
        let tint: CompositionBrush = g.cast()?;
        let body_of = |source: &CompositionBrush| -> Result<SpriteVisual> {
            let masked = c.CreateMaskBrush()?;
            masked.SetMask(&cut)?;
            masked.SetSource(source)?;
            let v = c.CreateSpriteVisual()?;
            v.SetOffset(at)?;
            v.SetSize(size)?;
            v.SetBrush(&masked)?;
            Ok(v)
        };
        let parts = [body_of(&behind)?, body_of(&tint)?];
        for v in &parts {
            root.Children()?.InsertAtTop(v)?;
        }

        Ok(Liquid {
            gfx: gfx.clone(),
            pour,
            mask,
            field: RefCell::new(Vec::new()),
            root,
            cap,
            pane: rest,
            bud,
            bounds,
            reach,
            talk: Cell::new(true),
            let_go: Cell::new(f32::NEG_INFINITY),
            start: Instant::now(),
            back,
            scale: k,
        })
    }

    /// How long the drawn outline takes to hand back to the glass at the end.
    pub fn settle(&self) -> Duration {
        self.pour.settle
    }

    /// How long this run takes: out and back are timed apart, so each can be given its own pace.
    pub fn length(&self) -> Duration {
        if self.back { self.pour.back } else { self.pour.span }
    }

    /// How far through the pour it is: 0 at the start, 1 at the end of its travel.
    pub fn progress(&self, now: Instant) -> f32 {
        let gone = now.saturating_duration_since(self.start).as_secs_f32() / self.length().as_secs_f32().max(0.001);
        if self.back { 1.0 - gone } else { gone }.clamp(0.0, 1.0)
    }

    /// Move it on. `false` once there is nothing left to draw.
    pub fn step(&mut self, now: Instant) -> Result<bool> {
        let p = self.progress(now);
        let body = self.state(p);
        self.paint(&body)?;
        Ok(if self.back { p > 0.001 } else { p < 0.999 })
    }

    /// Where the liquid is at `p` of the way through.
    fn state(&self, p: f32) -> Body {
        let t = p * self.length().as_secs_f32();
        let travel = Spring::new(self.pour.travel_omega, self.pour.travel_zeta);
        let grow = Spring::new(self.pour.grow_omega, self.pour.grow_zeta);
        let hw = grow.sample(self.bud.h.0, 0.0, self.pane.h.0, t).0.max(0.5);
        let hh = grow.sample(self.bud.h.1, 0.0, self.pane.h.1, t).0.max(0.5);
        let cx = travel.sample(self.bud.c.0, 0.0, self.pane.c.0, t).0;
        let r = grow.sample(self.bud.r, 0.0, self.pane.r, t).0.clamp(0.0, hw.min(hh));
        let side = Box2::new((cx, self.cap.c.1), (hw, hh), r);
        // One body while the pull bridges the gap between them; two as soon as it does not.
        let gap = (side.c.0 - hw) - self.cap.right();
        let talk = gap <= 2.0 * self.reach;
        if self.talk.get() && !talk {
            self.let_go.set(p);
        }
        self.talk.set(talk);
        // Each mouth springs back a little as the thread parts, then settles.
        let swell = if talk {
            0.0
        } else {
            let u = (p - self.let_go.get()) * self.length().as_secs_f32() / self.pour.recoil_for.as_secs_f32();
            if u >= 0.0 && u < 1.0 { self.pour.recoil * self.reach * (1.0 - u).powi(2) } else { 0.0 }
        };
        Body { a: self.cap, b: side, reach: self.reach, swell }
    }

    /// Draw the body of the liquid for this frame: its outline as the mask that cuts the glass.
    fn paint(&self, body: &Body) -> Result<()> {
        let (bx, by, bw, bh) = self.bounds;
        let w = bw.max(1.0).ceil() as u32;
        let h = bh.max(1.0).ceil() as u32;
        let mut field = self.field.borrow_mut();
        field.clear();
        field.reserve((w * h) as usize);
        for y in 0..h {
            let wy = by + y as f32 + 0.5;
            for x in 0..w {
                field.push(body.field(bx + x as f32 + 0.5, wy));
            }
        }
        // How far inside the liquid a pixel is, in pixels: the pull divided by how fast it falls
        // off. That is what turns a sampled outline into a rim with one clean pixel of softness.
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let up = y.saturating_sub(1) * w;
            let down = (y + 1).min(h - 1) * w;
            let row = y * w;
            for x in 0..w {
                let i = (row + x) as usize;
                let gx = (field[(row + (x + 1).min(w - 1)) as usize] - field[(row + x.saturating_sub(1)) as usize]) / 2.0;
                let gy = (field[(down + x) as usize] - field[(up + x) as usize]) / 2.0;
                let g = (gx * gx + gy * gy).sqrt().max(1e-3);
                let a = (field[i] / g + 0.5).clamp(0.0, 1.0);
                if a <= 0.002 {
                    continue;
                }
                let v = (a * 255.0 + 0.5) as u8;
                px[i * 4] = v;
                px[i * 4 + 1] = v;
                px[i * 4 + 2] = v;
                px[i * 4 + 3] = v;
            }
        }
        let bmp = Bitmap::new(w, h, px);
        self.mask.paint(w as f32, h as f32, 1.0, |p| {
            p.image(&bmp, Rect { x: 0.0, y: 0.0, w: w as f32, h: h as f32 }, 0.0, 1.0);
        })
    }

    /// Whether the neck is still there, for what is drawn on top of it.
    pub fn joined(&self) -> bool {
        self.talk.get()
    }
}
