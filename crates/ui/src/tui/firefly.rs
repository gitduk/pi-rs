//! Input-box firefly animation shown while a run is active.

use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Style as RStyle};

use super::Ui;
use super::view::{View, Work};
use pi_store::theme::PaletteColor;

#[derive(Clone, Copy)]
pub(super) struct FireflySeg {
    k: u64,
    x0: f64,
    x1: f64,
    y0: f64,
    y1: f64,
}

pub(super) struct EditorFirefly {
    halo: Vec<(u16, u16, RStyle)>,
    dot_x: u16,
    dot_y: u16,
    dot_fg: RColor,
}

impl EditorFirefly {
    pub(super) fn paint_halo(&self, frame: &mut ratatui::Frame<'_>) {
        let buf = frame.buffer_mut();
        for &(x, y, bg) in &self.halo {
            buf[(x, y)].set_style(bg);
        }
    }

    pub(super) fn paint_dot(&self, frame: &mut ratatui::Frame<'_>, caret_pos: Option<(u16, u16)>) {
        if Some((self.dot_x, self.dot_y)) == caret_pos {
            return;
        }
        let cell = &mut frame.buffer_mut()[(self.dot_x, self.dot_y)];
        if cell.symbol() == " " {
            cell.set_symbol("•");
            cell.set_fg(self.dot_fg);
        }
    }
}

fn rand01(mut x: u64) -> f64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x >> 11) as f64 / ((1u64 << 53) as f64)
}

fn firefly_pos(work: &Work, width: usize, height: usize) -> (f64, f64, f64) {
    const SEG_SECS: f64 = 1.6;
    const MIN_SPEED: f64 = 14.0;
    const MAX_SPEED: f64 = 38.0;
    let t = work.since.elapsed().as_secs_f64();
    let seed = work.seed;
    let norm = ((work.input_chars as f64).max(1.0).ln() / 2000.0_f64.ln()).clamp(0.0, 1.0);
    let speed_cap = MIN_SPEED + norm * (MAX_SPEED - MIN_SPEED);
    // Quintic smootherstep peaks at slope 1.875: cap each hop distance so
    // peak horizontal speed stays within `speed_cap`.
    let max_hop = speed_cap * SEG_SECS / 1.875;
    let lo = 2.0_f64.min(width.saturating_sub(1) as f64 * 0.5);
    let hi = (width.saturating_sub(2) as f64).max(lo);
    let h_max = (height.saturating_sub(1)) as f64;

    let next_x = |from: f64, seg: u64| {
        let dir = if rand01(seed ^ seg.wrapping_mul(0x517c_c1b7_2722_0a95)) < 0.5 {
            -1.0
        } else {
            1.0
        };
        let r = rand01(seed ^ seg.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        // Continuous quartic inverse-CDF curve (`r^4`): naturally concentrates
        // probability near rest/low speed with a long tail up to `max_hop`.
        let raw = from + dir * r.powi(4) * max_hop;
        // Reflect cleanly off the input edges like a trapped firefly.
        let bounced = if raw < lo {
            lo + (lo - raw)
        } else if raw > hi {
            hi - (raw - hi)
        } else {
            raw
        };
        bounced.clamp(lo, hi)
    };
    let next_y = |seg: u64| {
        if h_max <= 0.0 {
            0.0
        } else {
            rand01(seed ^ seg.wrapping_mul(5).wrapping_add(1)) * h_max
        }
    };

    let phase = t / SEG_SECS;
    let k = phase.floor() as u64;
    let previous = work.firefly.get();
    let mut seg = previous.unwrap_or_else(|| {
        let start_x = lo + rand01(seed ^ 3) * (hi - lo);
        FireflySeg {
            k: 0,
            x0: start_x,
            x1: next_x(start_x, 1),
            y0: next_y(0),
            y1: next_y(1),
        }
    });
    while seg.k < k {
        seg.k += 1;
        seg.x0 = seg.x1;
        seg.x1 = next_x(seg.x0, seg.k + 1);
        seg.y0 = seg.y1;
        seg.y1 = next_y(seg.k + 1);
    }
    if previous.is_none_or(|old| old.k != seg.k) {
        work.firefly.set(Some(seg));
    }

    let u = phase.fract();
    let s = u * u * u * (u * (u * 6.0 - 15.0) + 10.0);
    let flutter = (t * 5.2 + rand01(seed ^ 17) * std::f64::consts::TAU).sin() * 0.35;
    let cx = (seg.x0 + (seg.x1 - seg.x0) * s + flutter).clamp(lo, hi);
    let cy = if h_max <= 0.0 {
        0.0
    } else {
        (seg.y0 + (seg.y1 - seg.y0) * s).clamp(0.0, h_max)
    };
    let wave = 0.5 + 0.5 * (t * 2.1 + rand01(seed ^ 99) * std::f64::consts::TAU).sin();
    let pulse = 0.25 + 0.75 * wave * wave;
    (cx, cy, pulse)
}

impl Ui {
    pub(super) fn editor_firefly(&self, view: &View, area: Rect) -> Option<EditorFirefly> {
        if !self.paint.color || area.width == 0 || area.height == 0 {
            return None;
        }
        let work = view.state.work.as_ref()?;
        let rgb = |color| match color {
            Some(RColor::Rgb(r, g, b)) => Some((r, g, b)),
            _ => None,
        };
        let base_rgb = self.band.and_then(|b| rgb(b.bg)).or(self.tty_bg)?;
        let lerp = |a: u8, b: u8, w: f64| -> u8 {
            (f64::from(b) + (f64::from(a) - f64::from(b)) * w)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        let blend_rgb = |a: (u8, u8, u8), b: (u8, u8, u8), w: f64| {
            (lerp(a.0, b.0, w), lerp(a.1, b.1, w), lerp(a.2, b.2, w))
        };
        let syntax = self.paint.theme.syntax;
        let firefly_rgb = if work.waiting_retry().is_some() {
            rgb(self.rat_style(&self.paint.theme.status.warn).fg)
                .unwrap_or_else(|| PaletteColor::Peach.rgb(syntax))
        } else {
            blend_rgb(
                PaletteColor::Yellow.rgb(syntax),
                PaletteColor::Green.rgb(syntax),
                0.28,
            )
        };

        let (cx, cy, pulse) = firefly_pos(work, area.width as usize, area.height as usize);
        const HALF_X: f64 = 4.0;
        const HALF_Y: f64 = 1.2;
        const MAX_BG: f64 = 0.28;
        let x0 = (cx - HALF_X).floor().max(0.0) as usize;
        let x1 = ((cx + HALF_X).ceil() as usize).min(area.width as usize - 1);
        let y0 = (cy - HALF_Y).floor().max(0.0) as usize;
        let y1 = ((cy + HALF_Y).ceil() as usize).min(area.height as usize - 1);

        let mut halo = Vec::with_capacity((x1 - x0 + 1) * (y1 - y0 + 1));
        for y in y0..=y1 {
            let dy = (y as f64 - cy) / HALF_Y;
            for x in x0..=x1 {
                let dx = (x as f64 - cx) / HALF_X;
                let r2 = dx * dx + dy * dy;
                if r2 >= 1.0 {
                    continue;
                }
                let falloff = (1.0 - r2) * (1.0 - r2);
                let (r, g, b) = blend_rgb(firefly_rgb, base_rgb, falloff * MAX_BG * pulse);
                halo.push((
                    area.x + x as u16,
                    area.y + y as u16,
                    RStyle::new().bg(RColor::Rgb(r, g, b)),
                ));
            }
        }
        let dot_x = area.x + (cx.round() as u16).min(area.width - 1);
        let dot_y = area.y + (cy.round() as u16).min(area.height - 1);
        let (r, g, b) = blend_rgb(firefly_rgb, base_rgb, 0.20 + 0.80 * pulse);
        Some(EditorFirefly {
            halo,
            dot_x,
            dot_y,
            dot_fg: RColor::Rgb(r, g, b),
        })
    }
}
