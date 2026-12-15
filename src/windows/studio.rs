//! The small software-drawn parts of the Windows client: artwork, surfaces,
//! focus rings and icons. Text is still drawn by Windows and all interactive
//! controls remain real, tab-accessible Win32 controls.
type Color = u32;
type Point = (f32, f32);
pub const BG: Color = 0x101118;
pub const FIELD: Color = 0x191b25;
pub const PANEL: Color = 0x0b0d13;
pub const TEXT: Color = 0xf1f3fc;
pub const MUTED: Color = 0xa0a6bb;
pub const ACCENT: Color = 0x78f0d0;
pub const ERROR: Color = 0xffac89;
pub const BORDER: Color = 0x2b2e3b;
pub const HINT: Color = 0x8c94ab;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Area {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn inset(self, left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self::new(
            self.x + left,
            self.y + top,
            self.w - left - right,
            self.h - top - bottom,
        )
    }

    pub fn scaled(self, dpi: i32) -> Self {
        let px = |x| (x * dpi + 48) / 96;
        Self::new(
            px(self.x),
            px(self.y),
            px(self.x + self.w) - px(self.x),
            px(self.y + self.h) - px(self.y),
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub w: i32,
    pub h: i32,
    pub input: Area,
    pub edit: Area,
    pub run: Area,
    pub preview: Area,
    pub output: Area,
    pub log: Area,
    pub copy: Area,
}

impl Layout {
    pub fn new(w: i32, h: i32, output_visible: bool) -> Self {
        let width = (w - if w < 760 { 48 } else { 88 }).clamp(400, 940);
        let x = (w - width) / 2;
        let button_width = if w < 760 { 96 } else { 112 };
        let offset = if output_visible {
            0
        } else {
            (h - 620).max(0) / 2
        };
        let y = h - offset - if h < 520 { 103 } else { 125 };
        let run = Area::new(x + width - button_width, y, button_width, 52);
        let preview = Area::new(run.x - button_width - 12, y, button_width, 52);
        let input = Area::new(x, y, preview.x - x - 12, 52);
        let edit = input.inset(45, 15, 13, 13);
        let output = Area::new(x, 92, width, (y - 117).max(92));
        let log = output.inset(20, 66, 14, 18);
        let copy = Area::new(x + width - 97, output.y + 11, 83, 31);
        Self {
            w,
            h,
            input,
            edit,
            run,
            preview,
            output,
            log,
            copy,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Font {
    Brand,
    Headline,
    Body,
    Button,
    Detail,
}

#[derive(Debug)]
pub struct Label {
    pub area: Area,
    pub text: String,
    pub color: Color,
    pub font: Font,
    pub centered: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Run,
    Preview,
    Copy,
    Copied,
}

#[derive(Default)]
pub struct ButtonState {
    pub hover: bool,
    pub pressed: bool,
    pub focus: bool,
    pub disabled: bool,
}

pub struct View<'a> {
    pub output: bool,
    pub focused: bool,
    pub status: &'a str,
    pub color: Color,
    pub busy: bool,
}

// Pixels are top-down BGRX (0x00RRGGBB), ready for a 32-bit Windows DIB.
pub struct Frame {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
    pub labels: Vec<Label>,
    k: f32,
}

fn blend(a: Color, b: Color, amount: f32) -> Color {
    let t = (amount.clamp(0., 1.) * 256.) as u32;
    let mix = |mask| (((a & mask) * (256 - t) + (b & mask) * t) >> 8) & mask;
    mix(0xff00ff) | mix(0xff00)
}

impl Frame {
    fn new(width: i32, height: i32, dpi: i32, color: Color) -> Self {
        Self {
            width,
            height,
            pixels: vec![color; width as usize * height as usize],
            labels: Vec::new(),
            k: dpi as f32 / 96.,
        }
    }

    fn label(&mut self, area: Area, font: Font, color: Color, centered: bool, text: &str) {
        self.labels.push(Label {
            area,
            font,
            color,
            centered,
            text: text.to_owned(),
        });
    }

    fn bounds(&self, x: f32, y: f32, r: f32, b: f32) -> (i32, i32, i32, i32) {
        (
            (x.floor() as i32).max(0),
            (y.floor() as i32).max(0),
            (r.ceil() as i32).min(self.width),
            (b.ceil() as i32).min(self.height),
        )
    }

    fn put(&mut self, x: i32, y: i32, c: Color, a: f32) {
        let i = (y * self.width + x) as usize;
        self.pixels[i] = blend(self.pixels[i], c, a)
    }

    fn panel(&mut self, area: Area, radius: f32, fill: Color, edge: Color) {
        let k = self.k;
        let (x0, y0, x1, y1) = (
            area.x as f32 * k,
            area.y as f32 * k,
            (area.x + area.w) as f32 * k,
            (area.y + area.h) as f32 * k,
        );
        let rad = (radius * k).min((x1 - x0) * 0.5).min((y1 - y0) * 0.5);
        let (l, t, r, b) = self.bounds(x0, y0, x1, y1);
        if r <= l || b <= t {
            return;
        }
        for y in t..b {
            let d = ((y as f32 + 0.5 - y0).min(y1 - y as f32 - 0.5)).max(0.);
            let bend = |rad: f32| {
                if d >= rad {
                    0.
                } else {
                    rad - (d * (2. * rad - d)).max(0.).sqrt()
                }
            };
            let offset = bend(rad);
            for x in l..r {
                let dx = (x as f32 + 0.5 - x0).min(x1 - x as f32 - 0.5) - offset;
                if dx > k + 0.5 && d > k + 0.5 {
                    self.pixels[(y * self.width + x) as usize] = fill;
                } else if dx > -0.5 {
                    let dist = dx.min(d);
                    let shaded = blend(edge, fill, dist - k + 0.5);
                    self.put(x, y, shaded, dist + 0.5);
                }
            }
        }
    }

    fn line(&mut self, a: Point, b: Point, width: f32, color: Color) {
        let k = self.k;
        let (ax, ay) = (a.0 * k, a.1 * k);
        let (bx, by) = (b.0 * k, b.1 * k);
        let width = width * k * 0.5 + 0.5;
        let (l, t, r, b) = self.bounds(
            ax.min(bx) - width,
            ay.min(by) - width,
            ax.max(bx) + width,
            ay.max(by) + width,
        );
        let (vx, vy) = (bx - ax, by - ay);
        let len = (vx * vx + vy * vy).max(0.01);
        for y in t..b {
            let py = y as f32 + 0.5 - ay;
            for x in l..r {
                let px = x as f32 + 0.5 - ax;
                let s = ((px * vx + py * vy) / len).clamp(0., 1.);
                let (dx, dy) = (px - s * vx, py - s * vy);
                let d = dx * dx + dy * dy;
                if d < width * width {
                    self.put(x, y, color, width - d.sqrt())
                }
            }
        }
    }

    fn path(&mut self, pts: &[Point], width: f32, color: Color) {
        for edge in pts.windows(2) {
            self.line(edge[0], edge[1], width, color);
        }
    }

    // Filled convex icon faces with a vertical color ramp.
    fn face(&mut self, pts: &[Point], top: Color, bottom: Color) {
        let k = self.k;
        let y0 = pts.iter().map(|p| p.1 * k).fold(f32::INFINITY, f32::min);
        let y1 = pts
            .iter()
            .map(|p| p.1 * k)
            .fold(f32::NEG_INFINITY, f32::max);
        for y in (y0.floor() as i32).max(0)..(y1.ceil() as i32).min(self.height) {
            let fy = (y as f32 + 0.5) / k;
            let mut left = f32::INFINITY;
            let mut right = f32::NEG_INFINITY;
            for i in 0..pts.len() {
                let a = pts[i];
                let b = pts[(i + 1) % pts.len()];
                if (a.1 > fy) != (b.1 > fy) {
                    let x = (a.0 + (fy - a.1) * (b.0 - a.0) / (b.1 - a.1)) * k;
                    left = left.min(x);
                    right = right.max(x);
                }
            }
            let color = blend(top, bottom, (fy * k - y0) / (y1 - y0).max(1.));
            for x in (left.floor() as i32).max(0)..(right.ceil() as i32).min(self.width) {
                self.put(
                    x,
                    y,
                    color,
                    (right.min(x as f32 + 1.) - left.max(x as f32)).max(0.),
                );
            }
        }
    }

    fn glow(&mut self, center: Point, rx: f32, ry: f32, color: Color, opacity: f32) {
        let k = self.k;
        let (cx, cy, rx, ry) = (center.0 * k, center.1 * k, rx * k, ry * k);
        let (l, t, r, b) = self.bounds(cx - rx, cy - ry, cx + rx, cy + ry);
        for y in t..b {
            let dy = (y as f32 + 0.5 - cy) / ry;
            for x in l..r {
                let dx = (x as f32 + 0.5 - cx) / rx;
                let weight = 1. - dx * dx - dy * dy;
                if weight > 0. {
                    self.put(x, y, color, weight * weight * opacity)
                }
            }
        }
    }

    fn dot(&mut self, p: Point, r: f32, c: Color) {
        self.line(p, p, 2. * r, c)
    }

    fn branch(&mut self, x: f32, y: f32, color: Color) {
        self.line((x - 5., y - 7.), (x - 5., y + 7.), 1.6, color);
        self.path(
            &[
                (x - 5., y + 4.),
                (x - 3., y + 1.),
                (x + 2., y),
                (x + 5., y - 3.),
                (x + 5., y - 6.),
            ],
            1.6,
            color,
        );
        for p in [(x - 5., y - 7.), (x - 5., y + 7.), (x + 5., y - 6.)] {
            self.dot(p, 3., color);
            self.dot(p, 1.45, FIELD);
        }
    }

    fn brand(&mut self, x: f32, y: f32) {
        let p = |a: f32, b: f32| (x + a, y + b);
        self.face(
            &[p(-15., -8.), p(0., -16.), p(15., -8.), p(0., 0.)],
            0xbdfff2,
            0x7bedd2,
        );
        self.face(
            &[p(-15., -5.), p(-1.5, 2.), p(-1.5, 17.), p(-15., 10.)],
            0x8179fa,
            0x5354d2,
        );
        self.face(
            &[p(1.5, 2.), p(15., -5.), p(15., 10.), p(1.5, 17.)],
            0x57d8c5,
            0x239695,
        );
    }

    fn shield(&mut self, x: f32, y: f32) {
        let p = |a: f32, b: f32| (x + a, y + b);
        self.path(
            &[
                p(0., -8.),
                p(7., -5.),
                p(6., 2.),
                p(4., 5.),
                p(0., 8.),
                p(-4., 5.),
                p(-6., 2.),
                p(-7., -5.),
                p(0., -8.),
            ],
            1.5,
            ACCENT,
        );
        self.path(&[p(-3., 0.), p(-1., 2.), p(3., -2.)], 1.4, ACCENT);
    }

    // Original isometric illustration. It scales with the window and disappears
    // completely whenever the user needs the space for a plan, error or log.
    fn artwork(&mut self, cx: f32, cy: f32, s: f32) {
        let p = |x: f32, y: f32| (cx + x * s, cy + y * s);
        self.glow(p(-48., 0.), 218. * s, 110. * s, 0x5640ac, 0.24);
        self.glow(p(66., -10.), 204. * s, 112. * s, 0x167879, 0.21);
        for row in -5i32..=5 {
            for col in -16i32..=16 {
                let x = col as f32 * 17.;
                let y = row as f32 * 17.;
                let fade = 1. - (x / 282.).powi(2) - (y / 103.).powi(2);
                if fade > 0. {
                    self.dot(p(x, y), 0.92 * s, blend(BG, 0x44485f, fade))
                }
            }
        }
        for (side, c) in [(-1., 0x9585ff), (1., 0x51dec8)] {
            let faded = blend(BG, c, 0.3);
            let a = |x: f32, y: f32| p(x * side, y);
            for (dy, reach) in [(-26., 153.), (0., 222.), (26., 176.)] {
                let origin = a(61., 21. + dy * 0.43);
                let stop = a(reach, dy - 6.);
                self.path(&[origin, a(116., dy - 6.), stop], 1. * s, faded);
                self.dot(stop, 3.3 * s, faded);
                self.dot(stop, 1.9 * s, c);
            }
            for (x, y) in [(121., -50.), (202., -25.), (146., 44.)] {
                self.path(&[a(x - 3., y), a(x + 3., y)], 1.1 * s, blend(BG, c, 0.74));
                self.path(&[a(x, y - 3.), a(x, y + 3.)], 1.1 * s, blend(BG, c, 0.74));
            }
        }
        let diamond = |y: f32, w: f32| {
            [
                p(0., y - w * 0.49),
                p(w, y),
                p(0., y + w * 0.49),
                p(-w, y),
                p(0., y - w * 0.49),
            ]
        };
        for (y, w, bg, edge) in [
            (48., 85., 0x121727, 0x353655),
            (38., 85., 0x181f37, 0x4a5079),
            (27., 85., 0x252c50, 0x6e719f),
        ] {
            self.face(&diamond(y, w), bg, 0x171b2e);
            self.path(&diamond(y, w), 1.3 * s, edge);
        }
        self.glow(p(0., 28.), 94. * s, 48. * s, 0x635dff, 0.5);
        self.path(&diamond(27., 73.), 1.4 * s, 0x8176e7);
        self.glow(p(28., 18.), 76. * s, 43. * s, 0x18dfc5, 0.4);
        self.path(&[p(-85., 27.), p(0., 69.), p(85., 27.)], 1.5 * s, 0x9289de);
        self.path(&[p(0., 69.), p(85., 27.)], 1.5 * s, 0x51dac6);
        self.face(
            &[p(-57., -45.), p(0., -17.), p(0., 46.), p(-57., 18.)],
            0x877bf2,
            0x393583,
        );
        self.face(
            &[p(0., -17.), p(57., -45.), p(57., 18.), p(0., 46.)],
            0x44d7c0,
            0x13677a,
        );
        self.face(&diamond(-45., 57.), 0x8affe0, 0x4678ad);
        self.path(&diamond(-45., 57.), 1.6 * s, 0xb9fffa);
        self.path(
            &[
                p(-57., -45.),
                p(-57., 18.),
                p(0., 46.),
                p(57., 18.),
                p(57., -45.),
            ],
            1.6 * s,
            0x9ce9fb,
        );
        self.line(p(0., -17.), p(0., 46.), 1.6 * s, 0xb6fff3);
        self.path(
            &[p(-48., -44.), p(0., -68.), p(48., -44.)],
            1.1 * s,
            0xb3ffe7,
        );
        self.face(
            &[p(21., -12.), p(21., 15.), p(43., -9.)],
            0xf0fffa,
            0xaaffeb,
        );
        self.path(
            &[p(-44., -16.), p(-34., -2.), p(-44., 3.)],
            3. * s,
            0xe5e0ff,
        );
        self.line(p(-30., 9.), p(-17., 15.), 3. * s, 0xe5e0ff);
        self.glow(p(0., -17.), 32. * s, 20. * s, 0xb8f8ff, 0.21);
    }

    pub fn window(l: Layout, dpi: i32, view: View<'_>) -> Self {
        let mut f = Self::new((l.w * dpi + 48) / 96, (l.h * dpi + 48) / 96, dpi, BG);
        let x = l.input.x;
        let end = l.w - x;
        let center = l.w / 2;
        f.brand((x + 15) as f32, 34.);
        f.label(
            Area::new(x + 43, 16, 240, 36),
            Font::Brand,
            TEXT,
            false,
            "Run Any Repo",
        );
        f.shield((end - 147) as f32, 35.);
        f.label(
            Area::new(end - 132, 20, 140, 30),
            Font::Detail,
            MUTED,
            false,
            "Isolated execution",
        );
        f.line((0., 69.), (l.w as f32, 69.), 1., BORDER);
        if view.output {
            f.panel(l.output, 16., PANEL, BORDER);
            let y = l.output.y;
            f.dot(((x + 24) as f32, (y + 27) as f32), 4., view.color);
            f.label(
                Area::new(x + 38, y + 8, l.output.w - 156, 38),
                Font::Button,
                view.color,
                false,
                view.status,
            );
            f.line(
                ((x + 1) as f32, (y + 54) as f32),
                ((end - 1) as f32, (y + 54) as f32),
                1.,
                BORDER,
            );
        } else {
            let space = (l.input.y - 69).min(426);
            let s = ((space - 92) as f32 / 212.).clamp(0.53, 1.3);
            let cy = (l.input.y - space) as f32 + (space - 86) as f32 * 0.5;
            f.artwork(center as f32, cy - 5., s);
            let title = cy as i32 + (102. * s) as i32;
            f.label(
                Area::new(x, title, l.output.w, 44),
                Font::Headline,
                TEXT,
                true,
                "Run a GitHub project",
            );
            f.label(
                Area::new(x, title + 46, l.output.w, 26),
                Font::Body,
                MUTED,
                true,
                "Paste a public repository URL. Preview won’t run any code.",
            );
        }
        if view.focused && !view.busy {
            f.panel(l.input.inset(-3, -3, -3, -3), 15., 0x1c3537, 0x1c3537);
        }
        f.panel(
            l.input,
            12.,
            FIELD,
            if view.focused && !view.busy {
                0x69debf
            } else {
                0x383b4b
            },
        );
        f.branch((x + 22) as f32, (l.input.y + 26) as f32, HINT);
        f.label(
            Area::new(x, l.input.y + 65, l.output.w, 25),
            Font::Detail,
            MUTED,
            true,
            "Run may fetch a runtime image and pinned Python packages from PyPI.",
        );
        f
    }

    pub fn button(kind: Button, w: i32, h: i32, dpi: i32, state: ButtonState) -> Self {
        let ButtonState {
            hover,
            pressed,
            focus,
            disabled,
        } = state;
        let primary = kind == Button::Run;
        let small = matches!(kind, Button::Copy | Button::Copied);
        let (bg, edge, text) = if disabled {
            (0x20222e, 0x292d39, 0x7b8196)
        } else if primary {
            (
                if pressed {
                    0x53cfb3
                } else if hover {
                    0x9cffe1
                } else {
                    ACCENT
                },
                ACCENT,
                0x082e27,
            )
        } else if small {
            (
                if hover { 0x282c3a } else { PANEL },
                if hover { 0x43485a } else { PANEL },
                if hover { TEXT } else { MUTED },
            )
        } else {
            (
                if pressed {
                    0x282a38
                } else if hover {
                    0x343847
                } else {
                    0x20222d
                },
                0x3a3d4c,
                TEXT,
            )
        };
        let mut f = Self::new(w, h, dpi, if small { PANEL } else { BG });
        let area = Area::new(0, 0, (w * 96 + dpi / 2) / dpi, (h * 96 + dpi / 2) / dpi);
        let radius = if small { 8. } else { 12. };
        if focus && !disabled {
            f.panel(area, radius, if primary { TEXT } else { ACCENT }, TEXT);
            f.panel(area.inset(2, 2, 2, 2), radius - 2., BG, BG);
            f.panel(area.inset(4, 4, 4, 4), radius - 4., bg, edge);
        } else {
            f.panel(area, radius, bg, edge);
        }
        let x = area.w as f32 * 0.5;
        let y = area.h as f32 * 0.5;
        let (caption, pad) = match kind {
            Button::Run => {
                f.face(
                    &[(x - 23., y - 7.), (x - 23., y + 7.), (x - 12., y)],
                    text,
                    text,
                );
                ("Run", 18)
            }
            Button::Preview => ("Preview", 0),
            Button::Copy => {
                let a = Area::new((x - 28.) as i32, (y - 7.) as i32, 10, 11);
                f.panel(a, 2., bg, text);
                f.panel(Area::new(a.x + 4, a.y + 4, 10, 11), 2., bg, text);
                ("Copy", 19)
            }
            Button::Copied => ("Copied", 0),
        };
        f.label(
            area.inset(pad, 0, 0, 0),
            if small { Font::Detail } else { Font::Button },
            text,
            true,
            caption,
        );
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inside(a: Area, outer: Area) -> bool {
        a.w > 0
            && a.h > 0
            && a.x >= outer.x
            && a.y >= outer.y
            && a.x + a.w <= outer.x + outer.w
            && a.y + a.h <= outer.y + outer.h
    }

    #[test]
    fn controls_fit_at_compact_regular_and_maximized_sizes() {
        for width in [520, 560, 650, 759, 760, 880, 1024, 1440, 1920, 2560, 3840] {
            for height in [368, 382, 440, 519, 520, 582, 620, 820, 1080, 2160] {
                for output in [false, true] {
                    let l = Layout::new(width, height, output);
                    for dpi in [96, 120, 144, 168, 192, 216, 240, 288, 384, 480] {
                        let screen = Area::new(0, 0, width, height).scaled(dpi);
                        for area in [l.output, l.input, l.preview, l.run, l.copy, l.edit, l.log] {
                            assert!(
                                inside(area.scaled(dpi), screen),
                                "{area:?} {width} {height} @ {dpi}"
                            );
                        }
                        assert!(inside(l.edit.scaled(dpi), l.input.scaled(dpi)));
                        assert!(inside(l.log.scaled(dpi), l.output.scaled(dpi)));
                        assert!(inside(l.copy.scaled(dpi), l.output.scaled(dpi)));
                        assert!(l.copy.y + l.copy.h < l.log.y);
                        assert!(l.output.y + l.output.h < l.input.y);
                        assert!(l.input.x + l.input.w < l.preview.x);
                        assert!(l.preview.x + l.preview.w < l.run.x);
                        assert_eq!(l.run.y, l.input.y);
                        assert_eq!(l.run.y, l.preview.y);
                    }
                }
            }
        }
    }

    #[test]
    fn art_is_replaced_by_results_without_obscuring_controls() {
        for (w, h, dpi) in [
            (520, 368, 96),
            (880, 582, 120),
            (1024, 768, 144),
            (650, 440, 192),
        ] {
            for output in [false, true] {
                let l = Layout::new(w, h, output);
                let frame = Frame::window(
                    l,
                    dpi,
                    View {
                        output,
                        focused: true,
                        busy: false,
                        status: "Preview complete",
                        color: ACCENT,
                    },
                );
                let screen = Area::new(0, 0, w, h).scaled(dpi);
                assert_eq!(frame.width, screen.w);
                assert_eq!(frame.height, screen.h);
                assert_eq!(frame.pixels.len(), (screen.w * screen.h) as usize);
                assert!(frame
                    .labels
                    .iter()
                    .all(|label| inside(label.area.scaled(dpi), screen)));
                let title = frame
                    .labels
                    .iter()
                    .find(|label| label.font == Font::Headline);
                assert_eq!(title.is_none(), output);
                if output {
                    assert!(frame
                        .labels
                        .iter()
                        .any(|label| label.text == "Preview complete"));
                    let log = l.log.scaled(dpi);
                    assert_eq!(frame.pixels[(log.y * screen.w + log.x) as usize], PANEL);
                } else {
                    let body = frame
                        .labels
                        .iter()
                        .find(|label| label.font == Font::Body)
                        .unwrap();
                    assert!(body.area.y + body.area.h < l.input.y);
                    assert!(frame.pixels.iter().filter(|&&c| c != BG).count() > 10_000);
                }
            }
        }
    }

    #[test]
    fn buttons_have_visible_focus_hover_press_and_disabled_states() {
        let draw = |state| Frame::button(Button::Run, 112, 52, 96, state);
        let normal = draw(ButtonState::default());
        assert_eq!(normal.labels[0].text, "Run");
        assert!(normal.pixels.contains(&ACCENT));
        for state in [
            ButtonState {
                focus: true,
                ..Default::default()
            },
            ButtonState {
                hover: true,
                ..Default::default()
            },
            ButtonState {
                pressed: true,
                ..Default::default()
            },
            ButtonState {
                disabled: true,
                ..Default::default()
            },
        ] {
            assert!(normal.pixels != draw(state).pixels);
        }
        for (kind, caption) in [
            (Button::Preview, "Preview"),
            (Button::Copy, "Copy"),
            (Button::Copied, "Copied"),
        ] {
            assert_eq!(
                Frame::button(kind, 124, 47, 144, ButtonState::default()).labels[0].text,
                caption
            );
        }
    }
}
