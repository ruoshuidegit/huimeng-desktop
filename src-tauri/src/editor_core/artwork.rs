//! 移植网页 timeline_overlay_art 的 720 短边布局与装饰。先排版、再按输出画幅 2× 栅格化。
use super::{
    graphics::{parse_hex_color, system_font, Canvas, Rgba},
    model::{resolve_overlay_box, EditorError, NineGridAnchor, OverlayItem, SubtitleCue},
    styles::{Config, Frame, Motion, SubtitleStyle},
};
use ab_glyph::{point, Font, FontRef, ScaleFont};
use std::{fs, sync::OnceLock};

const CLEAR: Rgba = Rgba::new(0, 0, 0, 0);
fn rgb(s: &str) -> Rgba {
    parse_hex_color(s, Rgba::new(255, 255, 255, 255))
}
fn alpha(c: Rgba, a: u8) -> Rgba {
    Rgba { a, ..c }
}

fn font(token: &str) -> Result<FontRef<'static>, EditorError> {
    static SERIF: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    static LIGHT: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    static BOLD: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    let serif = token.starts_with("serif");
    let bold = token.ends_with("_bold");
    let (store, path, index) = if cfg!(target_os = "macos") {
        if serif {
            (
                &SERIF,
                "/System/Library/Fonts/Supplemental/Songti.ttc",
                if bold { 1 } else { 6 },
            )
        } else if bold {
            (&BOLD, "/System/Library/Fonts/STHeiti Medium.ttc", 0)
        } else {
            (&LIGHT, "/System/Library/Fonts/STHeiti Light.ttc", 0)
        }
    } else if cfg!(target_os = "windows") {
        if serif {
            (&SERIF, r"C:\Windows\Fonts\simsun.ttc", 0)
        } else if bold {
            (&BOLD, r"C:\Windows\Fonts\msyhbd.ttc", 0)
        } else {
            (&LIGHT, r"C:\Windows\Fonts\msyh.ttc", 0)
        }
    } else if serif {
        (
            &SERIF,
            "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
            2,
        )
    } else if bold {
        (
            &BOLD,
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
            2,
        )
    } else {
        (
            &LIGHT,
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            2,
        )
    };
    store
        .get_or_init(|| fs::read(path).ok())
        .as_ref()
        .and_then(|f| FontRef::try_from_slice_and_index(f, index).ok())
        .filter(|f| f.glyph_id('梦').0 != 0)
        .or_else(system_font)
        .ok_or_else(|| EditorError::not_found("找不到中文字体，请安装系统中文字体后重试"))
}

fn fallback_face_for_char(primary: &FontRef<'static>, ch: char) -> FontRef<'static> {
    if ch.is_whitespace() || primary.glyph_id(ch).0 != 0 {
        return primary.clone();
    }
    for token in ["sans_bold", "sans", "serif_bold", "serif"] {
        if let Ok(candidate) = font(token) {
            if candidate.glyph_id(ch).0 != 0 {
                return candidate;
            }
        }
    }
    if let Some(sys) = system_font() {
        if sys.glyph_id(ch).0 != 0 {
            return sys;
        }
    }
    primary.clone()
}

fn measure_with_fallback(text: &str, primary: &FontRef<'static>, size: f32, gap: f32) -> f32 {
    (text
        .chars()
        .map(|ch| {
            let face = fallback_face_for_char(primary, ch);
            let scaled = face.as_scaled(em(&face, size));
            scaled.h_advance(face.glyph_id(ch)) + gap
        })
        .sum::<f32>()
        - gap)
        .max(0.)
}

fn em(face: &FontRef, size: f32) -> f32 {
    size * face.height_unscaled() / face.units_per_em().unwrap_or(face.height_unscaled())
}

fn measure(text: &str, face: &FontRef, size: f32, gap: f32) -> f32 {
    let scaled = face.as_scaled(em(face, size));
    (text
        .chars()
        .map(|ch| scaled.h_advance(face.glyph_id(ch)) + gap)
        .sum::<f32>()
        - gap)
        .max(0.)
}

struct Lines<'a> {
    lines: Vec<String>,
    face: FontRef<'a>,
    size: f32,
    gap: f32,
    width: f32,
}

fn fit(
    text: &str,
    token: &str,
    px: f32,
    space: f32,
    gap: f32,
    rows: usize,
) -> Result<Lines<'static>, EditorError> {
    let face = font(token)?;
    let space = space.max(32.);
    let natural = measure(text, &face, px, gap);
    let low = (px * 0.73).round().max(15.);
    let mut size = px;
    if natural > space {
        let n = if measure(text, &face, low, gap) <= space {
            1
        } else {
            rows
        };
        size = (px * space * n as f32 / natural).floor().clamp(low, px);
    }
    let mut lines = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() && lines.len() < rows {
        if measure(rest, &face, size, gap) <= space {
            lines.push(rest.to_string());
            break;
        }
        let last = lines.len() + 1 == rows;
        let suffix = if last { "…" } else { "" };
        let mut count = 0;
        let mut available = space - measure(suffix, &face, size, gap);
        for ch in rest.chars() {
            available -= measure(&ch.to_string(), &face, size, 0.) + gap;
            if available < 0. {
                break;
            }
            count += 1;
        }
        if !last && rest.chars().count() <= 2 * count {
            count = rest.chars().count().div_ceil(2)
        }
        let idx = rest
            .char_indices()
            .nth(count.max(1))
            .map_or(rest.len(), |(i, _)| i);
        lines.push(format!("{}{suffix}", rest[..idx].trim_end()));
        rest = rest[idx..].trim_start();
    }
    let width = lines
        .iter()
        .map(|s| measure(s, &face, size, gap))
        .fold(0., f32::max);
    Ok(Lines {
        lines,
        face,
        size,
        gap,
        width,
    })
}

struct Art<'a> {
    cfg: &'a Config,
    theme: &'a str,
    ink: Rgba,
    muted: Rgba,
    accent: Rgba,
    trim: Rgba,
    scale: f32,
    limit: f32,
    max_h: f32,
    width: f32,
    height: f32,
    zoom: f32,
    canvas: Canvas,
}

impl<'a> Art<'a> {
    fn new(cfg: &'a Config, scale: f32, max_w: f32, max_h: f32) -> Self {
        let p = &cfg.palette;
        Self {
            cfg,
            theme: &cfg.ornament,
            ink: rgb(&p.primary_color),
            muted: rgb(&p.secondary_color),
            accent: rgb(&p.accent_color),
            trim: rgb(&p.border_color),
            scale,
            limit: (max_w / scale).max(245.),
            max_h,
            width: max_w,
            height: 0.,
            zoom: 1.,
            canvas: Canvas::new(0, 0, CLEAR),
        }
    }
    fn begin(&mut self, w: f32, h: f32, backing: bool) {
        let (w, h) = (w.ceil(), h.ceil());
        self.zoom = self.scale.min(self.width / w).min(self.max_h / h) * 2.;
        self.width = w;
        self.height = h;
        let (nw, nh) = (
            ((w * self.zoom / 2.).round() as u32).max(1) * 2,
            ((h * self.zoom / 2.).round() as u32).max(1) * 2,
        );
        self.canvas = Canvas::new(nw, nh, CLEAR);
        if !backing || self.cfg.palette.bg_alpha <= 0. {
            return;
        }
        let bg = rgb(&self.cfg.palette.bg_color);
        let cyber = self.theme == "cyber_slash";
        let density = self.cfg.palette.bg_alpha * if cyber { 173. } else { 128. };
        for (i, pix) in self.canvas.data.chunks_exact_mut(4).enumerate() {
            let x = (i as u32 % nw) as f32 * 2. / (nw - 1) as f32 - 1.;
            let y = (i as u32 / nw) as f32 * 2. / (nh - 1) as f32 - 1.;
            let dist = match self.theme {
                "ink_seal" => {
                    let (a, b) = if nw >= nh { (x, y) } else { (y, x) };
                    let jitter = (b * 94.).sin() * (b * 153. + a * 3.).cos();
                    (a.powi(4) + (b * (1. + 0.05 * jitter)).powi(4))
                        .sqrt()
                        .sqrt()
                        + 0.028 * jitter
                }
                "cyber_slash" => ((x + 0.12 * y).abs() / 0.86).max((y + 0.08 * x).abs() / 0.90),
                _ => (x.powi(4) + y.powi(4)).sqrt().sqrt(),
            };
            let k = ((1. - dist) / if cyber { 0.23 } else { 0.79 }).clamp(0., 1.);
            pix.copy_from_slice(&[
                bg.r,
                bg.g,
                bg.b,
                (density * k * k * (3. - 2. * k)).round() as u8,
            ]);
        }
    }

    fn line(&mut self, a: (f32, f32), b: (f32, f32), c: Rgba, px: f32) {
        let z = self.zoom;
        let n = (((a.0 - b.0).abs().max((a.1 - b.1).abs()) * z).ceil() as i32).max(1);
        let thick = (px * z).round().max(1.) as i32;
        for i in 0..=n {
            let t = i as f32 / n as f32;
            self.canvas.fill_rect(
                ((a.0 + (b.0 - a.0) * t) * z).round() as i32 - thick / 2,
                ((a.1 + (b.1 - a.1) * t) * z).round() as i32 - thick / 2,
                thick,
                thick,
                c,
            );
        }
    }
    fn poly(&mut self, pts: &[(f32, f32)], c: Rgba) {
        let z = self.zoom;
        let top = pts
            .iter()
            .map(|p| (p.1 * z).floor() as i32)
            .min()
            .unwrap_or(0);
        let bottom = pts
            .iter()
            .map(|p| (p.1 * z).ceil() as i32)
            .max()
            .unwrap_or(0);
        let mut spans = Vec::new();
        for row in top..bottom {
            let y = (row as f32 + 0.5) / z;
            spans.clear();
            for (a, b) in pts.iter().zip(pts.iter().cycle().skip(1)) {
                if (a.1 <= y) != (b.1 <= y) {
                    spans.push(((a.0 + (b.0 - a.0) * (y - a.1) / (b.1 - a.1)) * z).round() as i32);
                }
            }
            spans.sort_unstable();
            for s in spans.chunks_exact(2) {
                self.canvas.fill_rect(s[0], row, (s[1] - s[0]).max(1), 1, c);
            }
        }
    }
    fn flourish(&mut self, x: f32, y: f32, r: f32) {
        match self.theme {
            "glass_bar" => {
                self.line((x - 21., y), (x + 21., y), alpha(self.accent, 150), 2.);
                self.poly(
                    &[
                        (x - 3. * r, y),
                        (x - 1., y - 1.),
                        (x, y - r),
                        (x + 1., y - 1.),
                        (x + 3. * r, y),
                        (x + 1., y + 1.),
                        (x, y + r),
                        (x - 1., y + 1.),
                    ],
                    self.trim,
                );
            }
            "dossier_stamp" => {
                for i in -2i32..=2 {
                    let l = r * [1., 0.63, 0.38][i.unsigned_abs() as usize];
                    let u = x + i as f32 * 4.;
                    self.line((u, y - l), (u, y + l), self.accent, 2.);
                }
            }
            "cyber_slash" => {
                for (dx, c) in [(-7., self.accent), (0., self.trim), (7., self.trim)] {
                    let x = x + dx;
                    self.poly(
                        &[(x - 5., y + r), (x, y - r), (x + 5., y - r), (x, y + r)],
                        c,
                    );
                }
            }
            "vintage_frame" => {
                for (a, b) in [(r, 0.), (0., r), (-r, 0.), (0., -r)] {
                    for s in [-0.46, 0.46] {
                        let p = (x + a - b * s, y + b + a * s);
                        self.line((x, y), p, self.trim, 1.2);
                        self.line(p, (x + 1.7 * a, y + 1.7 * b), self.trim, 1.2);
                    }
                }
            }
            _ => {
                for i in [-r, r] {
                    for j in [-r, r] {
                        self.line((x + i, y), (x, y + j), self.trim, 1.25)
                    }
                }
                self.poly(
                    &[
                        (x - r / 2., y),
                        (x, y - r / 2.),
                        (x + r / 2., y),
                        (x, y + r / 2.),
                    ],
                    self.trim,
                )
            }
        }
    }
    fn rule(&mut self, l: f32, r: f32, y: f32) {
        if r - l < 16. {
            return;
        }
        match self.theme {
            "cyber_slash" => {
                self.poly(
                    &[(l, y + 3.), (l + 5., y - 2.), (r, y - 4.), (r - 15., y)],
                    self.accent,
                );
                self.poly(
                    &[(l, y + 3.), (l + 5., y - 2.), ((l + r) / 2., y - 3.)],
                    self.trim,
                );
            }
            "dossier_stamp" => {
                self.line((l, y), (r, y), alpha(self.trim, 170), 1.);
                self.line((l, y), (l + (r - l) * 0.24, y), self.accent, 3.);
            }
            _ => {
                self.poly(
                    &[(l, y - 1.1), (r, y), (l, y + 1.1)],
                    if self.theme == "glass_bar" {
                        self.accent
                    } else {
                        self.trim
                    },
                );
                if self.theme == "vintage_frame" {
                    self.line((l, y + 3.), (r, y + 3.), alpha(self.accent, 162), 0.5);
                }
            }
        }
    }

    // 先合并一整行的字形蒙版，再统一描边。基线由行内实际 ink bounds 决定。
    fn text(
        &mut self,
        lines: &Lines<'static>,
        x: f32,
        y: f32,
        color: Rgba,
        center: bool,
        hero: bool,
        spacing: f32,
        subtitle: Option<&SubtitleStyle>,
    ) {
        let z = self.zoom;
        let px = lines.size * z;
        let slant = hero && self.theme == "cyber_slash";
        for (n, line) in lines.lines.iter().enumerate() {
            let mut pen = 0.;
            let mut glyphs = vec![];
            for ch in line.chars() {
                let face = fallback_face_for_char(&lines.face, ch);
                let scale = em(&face, px);
                let scaled = face.as_scaled(scale);
                let id = face.glyph_id(ch);
                if let Some(g) = face.outline_glyph(id.with_scale_and_position(scale, point(pen, 0.)))
                {
                    glyphs.push(g);
                }
                pen += scaled.h_advance(id) + lines.gap * z;
            }
            if glyphs.is_empty() {
                continue;
            }
            let top = glyphs
                .iter()
                .map(|g| g.px_bounds().min.y)
                .fold(f32::MAX, f32::min);
            let bottom = glyphs
                .iter()
                .map(|g| g.px_bounds().max.y)
                .fold(f32::MIN, f32::max);
            let x0 = x * z
                - if center {
                    (pen - lines.gap * z) / 2.
                } else {
                    0.
                };
            let y0 = (y + n as f32 * (lines.size + spacing)) * z - (top + bottom) / 2.;
            let radius = (px * subtitle.map_or(0.026, |s| s.outline_width / 54.))
                .round()
                .max(1.) as i32;
            let edge = if let Some(spec) = subtitle {
                rgb(&spec.outline_color)
            } else if 0.2126 * color.r as f32 + 0.7152 * color.g as f32 + 0.0722 * (color.b as f32)
                < 115.
            {
                rgb("#FFFFFF")
            } else {
                rgb(&self.cfg.palette.shadow_color)
            };
            // 使用局部蒙版而非整帧。字形外沿取最大覆盖度，避免接缝重叠变粗。
            let pad = (px * 0.36).ceil() as i32 + 3;
            let w = (pen.ceil() as i32 + 2 * pad) as usize;
            let h = ((bottom - top).ceil() as i32 + 2 * pad) as usize;
            let mut mask = vec![0u8; w * h];
            for g in glyphs {
                let b = g.px_bounds();
                g.draw(|u, v, k| {
                    let dy = b.min.y + v as f32;
                    let x = pad
                        + (b.min.x + u as f32
                            - if slant {
                                0.13 * (dy - (top + bottom) * 0.5)
                            } else {
                                0.
                            })
                        .round() as i32;
                    let y = pad + (dy - top) as i32;
                    if x >= 0 && y >= 0 && x < w as i32 && y < h as i32 {
                        let a = &mut mask[y as usize * w + x as usize];
                        *a = (*a).max((k * 255.).round() as u8);
                    }
                });
            }
            let mut outline = mask.clone();
            for (idx, &a) in mask.iter().enumerate() {
                if a == 0 {
                    continue;
                }
                let (u, v) = (idx % w, idx / w);
                let r = radius as usize;
                if u >= r
                    && u + r < w
                    && v >= r
                    && v + r < h
                    && (a != 255
                        || mask[idx - 1] == 0
                        || mask[idx + 1] == 0
                        || mask[idx - w] == 0
                        || mask[idx + w] == 0)
                {
                    for j in v - r..=v + r {
                        for dst in &mut outline[j * w + u - r..=j * w + u + r] {
                            *dst = (*dst).max(a)
                        }
                    }
                }
            }
            let (ox, oy) = (x0.round() as i32 - pad, (y0 + top).round() as i32 - pad);
            let offset =
                subtitle.map_or(radius * 2, |s| (px * s.shadow_depth / 54.).round() as i32);
            for (idx, &a) in outline.iter().enumerate() {
                if a == 0 {
                    continue;
                }
                let (u, v) = (ox + (idx % w) as i32, oy + (idx / w) as i32);
                if slant {
                    self.canvas
                        .blend_pixel(u - radius, v + offset, alpha(self.accent, a));
                } else {
                    self.canvas.blend_pixel(
                        u + if subtitle.is_some() { offset } else { 0 },
                        v + offset,
                        alpha(edge, (a as f32 * 0.5) as u8),
                    );
                }
            }
            for (idx, &a) in outline.iter().enumerate() {
                if a == 0 {
                    continue;
                }
                let (u, v) = (ox + (idx % w) as i32, oy + (idx / w) as i32);
                self.canvas.blend_pixel(
                    u,
                    v,
                    alpha(
                        edge,
                        if subtitle.is_some() {
                            a
                        } else {
                            (a as f32 * 0.80) as u8
                        },
                    ),
                );
                if mask[idx] > 0 {
                    let mut ink = color;
                    if hero && matches!(self.theme, "ink_seal" | "vintage_frame") {
                        let k = ((idx / w) as f32 / h as f32 - 0.32).max(0.);
                        let mix = |a: u8, b: u8| (a as f32 * (1. - k) + b as f32 * k).round() as u8;
                        ink = Rgba::new(
                            mix(color.r, self.trim.r),
                            mix(color.g, self.trim.g),
                            mix(color.b, self.trim.b),
                            255,
                        );
                    }
                    self.canvas.blend_pixel(u, v, alpha(ink, mask[idx]));
                }
            }
        }
    }

    fn seal(&mut self, x: f32, y: f32, badge: &str) -> Result<(), EditorError> {
        let rows = if badge.chars().count() <= 2 { 1 } else { 2 };
        let cols = badge.chars().count().div_ceil(rows);
        let step = (44. / cols as f32).min(20.);
        let half = cols as f32 * step / 2. + 4.;
        let height = rows as f32 * step + 8.;
        let px = |v: f32| (v * self.zoom).round() as i32;
        self.canvas.fill_rounded_rect(
            px(x - half),
            px(y),
            px(2. * half),
            px(height),
            px(4.),
            self.accent,
        );
        self.canvas.stroke_rect(
            px(x - half + 2.),
            px(y + 2.),
            px(2. * half - 4.),
            px(height - 4.),
            px(1.).max(1),
            alpha(self.ink, 198),
        );
        for (i, ch) in badge.chars().enumerate() {
            let col = if rows == 1 { i } else { cols - 1 - i / rows };
            let chars = fit(
                &ch.to_string(),
                &self.cfg.typography.title_font,
                (step * 0.86).round(),
                60.,
                0.,
                1,
            )?;
            self.text(
                &chars,
                x + step * (col as f32 - (cols - 1) as f32 / 2.),
                y + 4. + step * ((i % rows) as f32 + 0.5),
                self.ink,
                true,
                false,
                0.,
                None,
            );
        }
        Ok(())
    }
    fn vertical(&mut self, name: &str, detail: &str, badge: &str) -> Result<(), EditorError> {
        let mut name: Vec<_> = name.chars().take(9).collect();
        if name.len() > 8 {
            name.truncate(7);
            name.push('…')
        }
        let mut cols = Vec::new();
        for part in detail.split(['·', '｜', '|']) {
            for col in part.trim().chars().collect::<Vec<_>>().chunks(9) {
                cols.push(col.to_vec());
            }
        }
        if cols.len() > 3 {
            cols = detail
                .chars()
                .collect::<Vec<_>>()
                .chunks(9)
                .map(|v| v.to_vec())
                .collect();
            if cols.len() > 3 {
                cols.truncate(3);
                cols[2][8] = '…'
            }
        }
        let step = (275 / name.len().max(1)).min(65) as f32;
        let seal_h = match badge.chars().count() {
            0 => 0.,
            1..=2 => 38.,
            _ => 57.,
        };
        let name_h = step * name.len() as f32;
        let detail_h = cols.iter().map(Vec::len).max().unwrap_or(0) as f32 * 29.;
        let block = (name_h + seal_h).max(detail_h).max(170.);
        self.begin(
            108. + if cols.is_empty() {
                0.
            } else {
                cols.len() as f32 * 35. + 20.
            },
            block + 52.,
            true,
        );
        let cx = self.width - 55.;
        if !badge.is_empty() {
            if self.theme == "ink_seal" && badge.chars().count() <= 6 {
                self.seal(cx, 18., badge)?;
            } else {
                self.text(
                    &fit(badge, &self.cfg.typography.body_font, 18., 85., 0., 1)?,
                    cx,
                    35.,
                    self.muted,
                    true,
                    false,
                    0.,
                    None,
                );
            }
        }
        let top = 26. + seal_h + (block - seal_h - name_h) / 2.;
        for (i, ch) in name.iter().enumerate() {
            let letter = fit(
                &ch.to_string(),
                &self.cfg.typography.title_font,
                (step * 0.88).round(),
                90.,
                0.,
                1,
            )?;
            self.text(
                &letter,
                cx,
                top + (i as f32 + 0.5) * step,
                self.ink,
                true,
                true,
                0.,
                None,
            );
        }
        if !cols.is_empty() {
            let x = cx - 42.;
            let mid = self.height / 2.;
            self.line((x, 21.), (x, mid - 13.), self.trim, 1.);
            self.line((x, mid + 13.), (x, self.height - 21.), self.trim, 1.);
            self.flourish(x, mid, 6.);
            for (col, chars) in cols.iter().enumerate() {
                for (i, c) in chars.iter().enumerate() {
                    let letter = fit(
                        &c.to_string(),
                        &self.cfg.typography.body_font,
                        25.,
                        85.,
                        0.,
                        1,
                    )?;
                    self.text(
                        &letter,
                        x - 27. - 35. * col as f32,
                        26. + (block - detail_h) / 2. + (i as f32 + 0.5) * 29.,
                        self.muted,
                        true,
                        false,
                        0.,
                        None,
                    );
                }
            }
        }
        Ok(())
    }
    fn vertical_scene(&mut self, title: &str, detail: &str, time: &str) -> Result<(), EditorError> {
        let mut title: Vec<_> = title.chars().take(11).collect();
        if title.len() > 10 {
            title.truncate(9);
            title.push('…');
        }
        let secondary_raw = [time.trim(), detail.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let mut cols = Vec::new();
        for part in secondary_raw.split(['·', '｜', '|']) {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            for col in trimmed.chars().collect::<Vec<_>>().chunks(10) {
                cols.push(col.to_vec());
            }
        }
        if cols.len() > 2 {
            cols = secondary_raw
                .chars()
                .collect::<Vec<_>>()
                .chunks(10)
                .map(|v| v.to_vec())
                .collect();
            if cols.len() > 2 {
                cols.truncate(2);
                if cols[1].len() >= 10 {
                    cols[1][9] = '…';
                }
            }
        }
        let step = (280 / title.len().max(1)).min(48) as f32;
        let sub_step = 26.;
        let title_h = step * title.len() as f32;
        let detail_h = cols.iter().map(Vec::len).max().unwrap_or(0) as f32 * sub_step;
        let block = title_h.max(detail_h).max(150.);
        self.begin(
            96. + if cols.is_empty() {
                0.
            } else {
                cols.len() as f32 * 32. + 18.
            },
            block + 48.,
            true,
        );
        let rule_x = 18.;
        let mid = self.height / 2.;
        self.line((rule_x, 20.), (rule_x, mid - 12.), self.trim, 2.);
        self.line((rule_x, mid + 12.), (rule_x, self.height - 20.), self.trim, 2.);
        self.flourish(rule_x, mid, 5.);
        let cx = rule_x + 36.;
        let top = 24. + (block - title_h) / 2.;
        for (i, ch) in title.iter().enumerate() {
            let letter = fit(
                &ch.to_string(),
                &self.cfg.typography.title_font,
                (step * 0.86).round().max(16.),
                86.,
                0.,
                1,
            )?;
            self.text(
                &letter,
                cx,
                top + (i as f32 + 0.5) * step,
                self.ink,
                true,
                true,
                0.,
                None,
            );
        }
        if !cols.is_empty() {
            let div_x = cx + 31.;
            self.line((div_x, 28.), (div_x, self.height - 28.), self.trim, 1.);
            for (col, chars) in cols.iter().enumerate() {
                for (i, c) in chars.iter().enumerate() {
                    let letter = fit(
                        &c.to_string(),
                        &self.cfg.typography.body_font,
                        22.,
                        80.,
                        0.,
                        1,
                    )?;
                    self.text(
                        &letter,
                        div_x + 22. + 32. * col as f32,
                        24. + (block - detail_h) / 2. + (i as f32 + 0.5) * sub_step,
                        self.muted,
                        true,
                        false,
                        0.,
                        None,
                    );
                }
            }
        }
        Ok(())
    }
    fn caption(
        &mut self,
        title: &str,
        detail: &str,
        badge: &str,
        time: &str,
    ) -> Result<(), EditorError> {
        let left = if matches!(self.theme, "cyber_slash" | "dossier_stamp") {
            36.
        } else {
            27.
        };
        let area = self.limit - left - 31.;
        let fonts = &self.cfg.typography;
        let mark = fit(badge, &fonts.body_font, 21., (area * 0.38).min(132.), 0., 1)?;
        let mark_w = if badge.is_empty() {
            0.
        } else {
            mark.width + 27.
        };
        let title = fit(
            title,
            &fonts.title_font,
            if time.is_empty() { 49. } else { 41. },
            area - mark_w,
            3.,
            1,
        )?;
        let clock = fit(time, &fonts.body_font, 23., area - 40., 1.5, 1)?;
        let desc = fit(detail, &fonts.body_font, 26., area, 0.7, 2)?;
        let span = (title.width + mark_w)
            .max(87.)
            .max(desc.width)
            .max(clock.width + 40.);
        let head = 25.
            + if time.is_empty() {
                0.
            } else {
                clock.size + 11.
            };
        let base = head + title.size;
        self.begin(
            left + span + 31.,
            base + 24.
                + if desc.lines.is_empty() {
                    12.
                } else {
                    24. + desc.lines.len() as f32 * (desc.size + 6.)
                },
            true,
        );
        if self.theme == "dossier_stamp" {
            self.line(
                (left - 14., head + 2.),
                (left - 14., base - 2.),
                self.accent,
                5.,
            );
            self.line(
                (left - 20., head + 2.),
                (left - 20., head + 14.),
                self.accent,
                1.5,
            );
        } else if self.theme == "cyber_slash" {
            self.poly(
                &[(9., base + 3.), (24., head), (30., head), (16., base + 3.)],
                self.trim,
            );
        }
        if !time.is_empty() {
            self.flourish(left + 12., 26. + clock.size / 2., 5.);
            self.text(
                &clock,
                left + 33.,
                26. + clock.size / 2.,
                self.muted,
                false,
                false,
                0.,
                None,
            );
        }
        self.text(
            &title,
            left,
            head + title.size / 2.,
            self.ink,
            false,
            true,
            0.,
            None,
        );
        if !badge.is_empty() {
            let x = left + title.width + 12.;
            if self.theme == "ink_seal" && badge.chars().count() <= 2 {
                self.seal(x + 23., base - 32., badge)?;
            } else {
                self.line((x, base - mark.size - 4.), (x, base - 3.), self.trim, 1.);
                self.text(
                    &mark,
                    x + 11.,
                    base - mark.size / 2. - 3.,
                    self.muted,
                    false,
                    false,
                    0.,
                    None,
                );
            }
        }
        self.rule(left, self.width - 20., base + 10.);
        if time.is_empty() && !matches!(self.theme, "dossier_stamp" | "cyber_slash") {
            self.flourish(left + (title.width / 2.).min(72.), base + 10., 5.);
        }
        self.text(
            &desc,
            left,
            base + 23. + desc.size / 2.,
            self.muted,
            false,
            false,
            6.,
            None,
        );
        Ok(())
    }
    fn centered(
        &mut self,
        title: &str,
        detail: &str,
        episode: &str,
        callout: bool,
    ) -> Result<(), EditorError> {
        let area = self.limit - 56.;
        let fonts = &self.cfg.typography;
        let title = fit(
            title,
            &fonts.title_font,
            if callout { 54. } else { 68. },
            area,
            if callout { 2. } else { 5. },
            2,
        )?;
        let sub = fit(
            detail,
            &fonts.body_font,
            if callout { 25. } else { 27. },
            area,
            1.,
            2,
        )?;
        let label = fit(episode, &fonts.body_font, 26., (area - 95.).max(80.), 2., 1)?;
        let span = 112f32
            .max(title.width)
            .max(sub.width)
            .max(label.width + 95.);
        let top = 22.
            + if episode.is_empty() {
                0.
            } else {
                label.size + 19.
            };
        let below = top + (title.size + 9.) * title.lines.len() as f32 - 9.;
        self.begin(
            span + 56.,
            below
                + 38.
                + if sub.lines.is_empty() {
                    0.
                } else {
                    sub.lines.len() as f32 * (sub.size + 7.) + 10.
                },
            true,
        );
        let mid = self.width / 2.;
        if !episode.is_empty() {
            let r = label.width / 2. + 12.;
            let cy = 21. + label.size / 2.;
            self.text(&label, mid, cy, self.trim, true, false, 0., None);
            for side in [-1., 1.] {
                let span = (mid - r - 26.).clamp(14., 83.);
                let (a, b) = (mid + r * side, mid + (r + span) * side);
                self.rule(a.min(b), a.max(b), cy);
                self.flourish(mid + (r + span + 6.) * side, cy, 4.);
            }
        }
        self.text(
            &title,
            mid,
            top + title.size / 2.,
            self.ink,
            true,
            true,
            9.,
            None,
        );
        let r = (self.width * 0.39).min(span * if callout { 0.52 } else { 0.32 });
        if callout {
            self.rule(mid - r, mid + r, below + 11.);
            if self.theme == "ink_seal" {
                for dx in [-r - 6., r + 6.] {
                    self.flourish(mid + dx, below + 11., 5.);
                }
            } else if matches!(self.theme, "glass_bar" | "vintage_frame") {
                self.flourish(mid, below + 11., 6.);
            }
        } else {
            self.line(
                (mid - r, below + 14.),
                (mid - 14., below + 14.),
                self.trim,
                1.,
            );
            self.line(
                (mid + 14., below + 14.),
                (mid + r, below + 14.),
                self.trim,
                1.,
            );
            self.flourish(mid, below + 14., 5.);
        }
        self.text(
            &sub,
            mid,
            below + 29. + sub.size / 2.,
            self.muted,
            true,
            false,
            7.,
            None,
        );
        Ok(())
    }
}

pub struct Layer {
    pub image: Canvas,
    pub x: i32,
    pub y: i32,
    pub motion: Motion,
    pub start_ms: u64,
    pub end_ms: u64,
}

pub fn card(
    frame: &Frame,
    ov: &OverlayItem,
    overlaps_subtitle: bool,
) -> Result<Layer, EditorError> {
    frame.validate()?;
    if ov.text.trim().is_empty() || ov.text.chars().count() > 240 {
        return Err(EditorError::invalid_input("包装文案应为 1–240 字"));
    }
    let cfg = frame.packaging.card(ov)?;
    let (w, h) = (frame.width, frame.height);
    let spec = &cfg.slots[&ov.slot_type];
    let scale = w.min(h) as f32 / 720. * if w < h { 1.22 } else { 1. } * spec.scale;
    let max_w = w as f32
        * if w < h {
            spec.max_width_ratio_9_16.min(0.83)
        } else {
            spec.max_width_ratio_16_9.min(0.90)
        };
    let max_h = h as f32 * if w < h { 0.54 } else { 0.66 };
    let mut art = Art::new(&cfg, scale, max_w.floor(), max_h.floor());
    let field = |name: &str| {
        ov.design
            .as_ref()
            .and_then(|v| v.fields.get(name))
            .map_or("", |s| s.trim())
    };
    let text = ov.text.trim();
    match ov.slot_type.as_str() {
        "character_intro" if spec.orientation == "vertical" => {
            art.vertical(text, field("subtitle"), field("badge"))?
        }
        "character_intro" => art.caption(text, field("subtitle"), field("badge"), "")?,
        "plot_caption" if spec.orientation == "vertical" => {
            art.vertical_scene(text, field("subtitle"), field("time_label"))?
        }
        "plot_caption" => art.caption(text, field("subtitle"), "", field("time_label"))?,
        "chapter_card" => art.centered(text, field("subtitle"), field("episode_label"), false)?,
        _ => art.centered(text, field("subtext"), "", true)?,
    }
    let image = art.canvas.downsample_2x();
    let (x, mut y) = resolve_overlay_box(
        &ov.slot_type,
        ov.anchor,
        image.width as i32,
        image.height as i32,
        w as i32,
        h as i32,
        &frame.platform_safe_zone,
    );
    if overlaps_subtitle
        && frame.packaging.subtitle_enabled
        && matches!(
            ov.anchor,
            NineGridAnchor::LowerLeft | NineGridAnchor::BottomCenter | NineGridAnchor::LowerRight
        )
    {
        y = y
            .min(h as i32 - frame.clearance()? - image.height as i32)
            .max(0);
    }
    let motion = Motion::for_card(
        &cfg.animation_default,
        ov.anchor,
        ov.end_ms.saturating_sub(ov.start_ms),
        w.min(h),
    );
    Ok(Layer {
        image,
        x,
        y,
        motion,
        start_ms: ov.start_ms,
        end_ms: ov.end_ms,
    })
}

pub fn subtitle(
    frame: &Frame,
    cue: &SubtitleCue,
    spec: &SubtitleStyle,
) -> Result<Layer, EditorError> {
    let (px, margin, _) = frame.metrics(spec);
    let cfg = super::styles::config(&frame.packaging.pack_code)?;
    let display_text = frame.packaging.apply_subtitle_display(&cue.text);
    let face = font(&spec.font)?;
    let width = measure_with_fallback(&display_text, &face, px, 0.);
    let line = Lines {
        face,
        size: px,
        lines: vec![display_text],
        gap: 0.,
        width,
    };
    let side = if frame.width < frame.height {
        0.82
    } else {
        0.90
    };
    let mut art = Art::new(&cfg, 1., frame.width as f32 * side, frame.height as f32);
    art.begin(width + px * 0.35, px * 1.38, false);
    art.text(
        &line,
        art.width / 2.,
        art.height / 2.,
        rgb(&spec.primary_color),
        true,
        false,
        0.,
        Some(spec),
    );
    let image = art.canvas.downsample_2x();
    Ok(Layer {
        x: frame.width.saturating_sub(image.width) as i32 / 2,
        y: frame.height.saturating_sub(margin + image.height) as i32,
        image,
        motion: Motion::default(),
        start_ms: cue.start_ms,
        end_ms: cue.end_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::styles::{Design, Packaging};

    #[test]
    fn cinematic_vertical_plaque_renders_vertical_intro_and_scene() {
        let frame = Frame {
            width: 1280,
            height: 720,
            platform_safe_zone: "standard".into(),
            packaging: Packaging {
                pack_code: "cinematic_vertical_plaque".into(),
                ..Default::default()
            },
        };
        let mut design_char = Design::default();
        design_char.fields.insert("subtitle".into(), "镇北王府嫡女 · 执掌暗卫".into());
        design_char.fields.insert("badge".into(), "领衔".into());
        let char_ov = OverlayItem {
            overlay_id: "c1".into(),
            slot_type: "character_intro".into(),
            text: "沈清霜".into(),
            start_ms: 0,
            end_ms: 2000,
            anchor: NineGridAnchor::MiddleRight,
            design: Some(design_char),
            style_preset: "cinematic_vertical_plaque".into(),
            fg_color: String::new(),
            bg_color: String::new(),
        };
        let char_layer = card(&frame, &char_ov, false).unwrap();
        assert!(char_layer.image.height > char_layer.image.width);

        let mut design_scene = Design::default();
        design_scene.fields.insert("time_label".into(), "三年前 · 冬夜".into());
        design_scene.fields.insert("subtitle".into(), "真相揭晓".into());
        let scene_ov = OverlayItem {
            overlay_id: "s1".into(),
            slot_type: "plot_caption".into(),
            text: "镇北王府密室".into(),
            start_ms: 0,
            end_ms: 2200,
            anchor: NineGridAnchor::MiddleLeft,
            design: Some(design_scene),
            style_preset: "cinematic_vertical_plaque".into(),
            fg_color: String::new(),
            bg_color: String::new(),
        };
        let scene_layer = card(&frame, &scene_ov, false).unwrap();
        assert!(scene_layer.image.height > scene_layer.image.width);
    }
}
