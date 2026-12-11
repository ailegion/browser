//! Drawing a media element's controls (`MediaPaint`): the play button,
//! the time, the seek bar with what is buffered and what was played,
//! the mute button and the volume slider, each where
//! `browser_layout::media::MediaPanel` puts it, which is where the tab
//! looks for the pointer.

use browser_layout::Rect;
use browser_layout::media::MediaPanel;
use browser_style::ComputedStyle;
use vello::kurbo::{BezPath, Cap, Circle, Join, Rect as KRect, RoundedRect, Stroke};
use vello::peniko::{Color, Fill, Mix};

use crate::{MediaPaint, Painter, content_box};

/// The colours of a set of controls: the strip behind them, the marks
/// and text, a slider's empty line, what is buffered on the seek bar.
struct Look {
    strip: Color,
    mark: Color,
    line: Color,
    buffered: Color,
}

/// A video's: light marks on a dark strip the picture shows through.
const OVER_PICTURE: Look = Look {
    strip: Color::from_rgba8(0, 0, 0, 150),
    mark: Color::from_rgba8(255, 255, 255, 255),
    line: Color::from_rgba8(255, 255, 255, 70),
    buffered: Color::from_rgba8(255, 255, 255, 140),
};

/// An audio element's: dark marks on a light box.
const ON_ITS_OWN: Look = Look {
    strip: Color::from_rgba8(0xf1, 0xf3, 0xf4, 255),
    mark: Color::from_rgba8(0x20, 0x21, 0x24, 255),
    line: Color::from_rgba8(0x20, 0x21, 0x24, 50),
    buffered: Color::from_rgba8(0x20, 0x21, 0x24, 110),
};

/// The colour of the time's text for a video's controls and an audio
/// element's (the tab shapes the text with it).
pub fn media_text_color(video: bool) -> [u8; 4] {
    if video { [255, 255, 255, 255] } else { [0x20, 0x21, 0x24, 255] }
}

impl Painter<'_> {
    /// The controls of the media element whose box is `rect`.
    pub(crate) fn media_controls(&mut self, rect: &Rect, style: &ComputedStyle, m: &MediaPaint) {
        let content = content_box(rect, style);
        if m.opacity <= 0.0 || content.width <= 0.0 || content.height <= 0.0 {
            return;
        }
        let panel = MediaPanel::new(content.width, content.height, m.video, m.label.width);
        let look = if m.video { &OVER_PICTURE } else { &ON_ITS_OWN };
        let t = self.transform;
        let (ox, oy) = (content.x as f64, content.y as f64);
        let at = |r: &Rect| KRect::new(ox + r.x as f64, oy + r.y as f64, ox + (r.x + r.width) as f64, oy + (r.y + r.height) as f64);
        let strip = at(&panel.strip);
        // Everything of the controls fades as one, and stays in the box.
        self.scene.push_layer(Fill::NonZero, Mix::Normal, m.opacity.min(1.0), t, &KRect::new(ox, oy, ox + content.width as f64, oy + content.height as f64));
        if m.video {
            self.scene.fill(Fill::NonZero, t, look.strip, None, &strip);
        } else {
            let radius = (strip.height() / 2.0).min(27.0);
            self.scene.fill(Fill::NonZero, t, look.strip, None, &RoundedRect::from_rect(strip, radius));
        }
        let middle = strip.y0 + strip.height() / 2.0;

        // Play (a triangle) or pause (two bars).
        if panel.play.width > 0.0 {
            let r = at(&panel.play);
            let cx = r.x0 + r.width() / 2.0;
            let half = (strip.height() * 0.2).clamp(4.0, 8.0);
            if m.paused {
                let mut path = BezPath::new();
                path.move_to((cx - half * 0.75, middle - half));
                path.line_to((cx + half, middle));
                path.line_to((cx - half * 0.75, middle + half));
                path.close_path();
                self.scene.fill(Fill::NonZero, t, look.mark, None, &path);
            } else {
                let bar = half * 0.62;
                for x in [cx - half * 0.85, cx + half * 0.85 - bar] {
                    self.scene.fill(Fill::NonZero, t, look.mark, None, &KRect::new(x, middle - half, x + bar, middle + half));
                }
            }
        }

        // The time.
        if panel.time.width > 0.0 {
            let top = strip.y0 as f32 + (strip.height() as f32 - m.label.height) / 2.0;
            for (offset, advance, run) in &m.label.runs {
                let place = Rect::new(content.x + panel.time.x + offset, top, *advance, m.label.height);
                self.text(&place, run, None);
            }
        }

        // The seek bar: its line, what is buffered, what was played,
        // and the handle at the position.
        if panel.seek.width > 0.0 {
            let r = at(&panel.seek);
            let piece = |from: f64, to: f64| RoundedRect::from_rect(KRect::new(r.x0 + r.width() * from, middle - 2.0, r.x0 + r.width() * to, middle + 2.0), 2.0);
            self.scene.fill(Fill::NonZero, t, look.line, None, &piece(0.0, 1.0));
            for &(from, to) in &m.buffered {
                let (from, to) = (f64::from(from.clamp(0.0, 1.0)), f64::from(to.clamp(0.0, 1.0)));
                if to > from {
                    self.scene.fill(Fill::NonZero, t, look.buffered, None, &piece(from, to));
                }
            }
            if let Some(played) = m.played {
                let played = f64::from(played.clamp(0.0, 1.0));
                if played > 0.0 {
                    self.scene.fill(Fill::NonZero, t, look.mark, None, &piece(0.0, played));
                }
                self.scene.fill(Fill::NonZero, t, look.mark, None, &Circle::new((r.x0 + r.width() * played, middle), 6.0));
            }
        }

        // Mute: a speaker, with its waves or crossed out.
        if panel.mute.width > 0.0 {
            let r = at(&panel.mute);
            let cx = r.x0 + r.width() / 2.0 - 3.0;
            let mut speaker = BezPath::new();
            speaker.move_to((cx - 7.0, middle - 3.0));
            speaker.line_to((cx - 3.0, middle - 3.0));
            speaker.line_to((cx + 2.0, middle - 7.0));
            speaker.line_to((cx + 2.0, middle + 7.0));
            speaker.line_to((cx - 3.0, middle + 3.0));
            speaker.line_to((cx - 7.0, middle + 3.0));
            speaker.close_path();
            self.scene.fill(Fill::NonZero, t, look.mark, None, &speaker);
            let stroke = Stroke::new(1.6).with_caps(Cap::Round).with_join(Join::Round);
            if m.silent {
                let mut cross = BezPath::new();
                cross.move_to((cx + 5.0, middle - 3.5));
                cross.line_to((cx + 12.0, middle + 3.5));
                cross.move_to((cx + 12.0, middle - 3.5));
                cross.line_to((cx + 5.0, middle + 3.5));
                self.scene.stroke(&stroke, t, look.mark, None, &cross);
            } else {
                // One wave for a low volume, two from the middle up.
                let waves = if m.volume >= 0.5 { 2 } else { 1 };
                for wave in 0..waves {
                    let reach = 3.0 + 3.5 * wave as f64;
                    let mut path = BezPath::new();
                    path.move_to((cx + 4.0 + reach * 0.5, middle - reach));
                    path.quad_to((cx + 4.0 + reach * 1.5, middle), (cx + 4.0 + reach * 0.5, middle + reach));
                    self.scene.stroke(&stroke, t, look.mark, None, &path);
                }
            }
        }

        // The volume slider.
        if panel.volume.width > 0.0 {
            let r = at(&panel.volume);
            let level = if m.silent { 0.0 } else { f64::from(m.volume.clamp(0.0, 1.0)) };
            let piece = |to: f64| RoundedRect::from_rect(KRect::new(r.x0, middle - 2.0, r.x0 + r.width() * to, middle + 2.0), 2.0);
            self.scene.fill(Fill::NonZero, t, look.line, None, &piece(1.0));
            if level > 0.0 {
                self.scene.fill(Fill::NonZero, t, look.mark, None, &piece(level));
            }
            self.scene.fill(Fill::NonZero, t, look.mark, None, &Circle::new((r.x0 + r.width() * level, middle), 5.0));
        }
        self.scene.pop_layer();
    }
}
