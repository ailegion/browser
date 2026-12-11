//! The controls of a media element with `controls` (HTML §4.8.11.13:
//! "the user agent should expose a user interface"): where each part is
//! in the element's content box. The painter draws them from this and
//! the tab finds what the pointer is on with it, so the two agree.
//!
//! A `<video>`'s controls are a strip along the bottom of its picture;
//! an `<audio>`'s are its whole box. From the left: the play button, the
//! time (position and duration), the seek bar, the mute button and the
//! volume slider. Parts that do not fit go, the least needed first: the
//! volume slider, then the time.

use crate::{Rect, TextFragment};

/// The size of an `<audio controls>` box (its natural size: it is laid
/// out as a replaced element).
pub const AUDIO_CONTROLS_SIZE: (f32, f32) = (300.0, 54.0);

/// The height of a video's strip of controls.
const STRIP: f32 = 40.0;
/// A button's width.
const BUTTON: f32 = 36.0;
/// The volume slider's width, and the space at the strip's ends and
/// around the time.
const VOLUME: f32 = 56.0;
const GAP: f32 = 8.0;
/// The least a seek bar is wide before another part goes.
const SEEK_MIN: f32 = 40.0;
/// How far above and below a slider's line a press still takes it.
const REACH: f32 = 10.0;

/// A part of the controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaPart {
    Play,
    Seek,
    Mute,
    Volume,
    /// The strip itself, between its parts.
    Strip,
    /// The picture above the strip (a video's).
    Picture,
}

/// Where the parts of a media element's controls are, in the
/// coordinates of its content box. A part that does not fit has no
/// width.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaPanel {
    pub strip: Rect,
    pub play: Rect,
    /// Where the time is written (its text starts at the left).
    pub time: Rect,
    /// The seek bar's line and the volume slider's: a value is a place
    /// along its width.
    pub seek: Rect,
    pub mute: Rect,
    pub volume: Rect,
}

impl MediaPanel {
    /// The controls in a content box `width` by `height`, of a video
    /// (a strip at the bottom) or not (the whole box), the time's text
    /// being `time_width` wide.
    pub fn new(width: f32, height: f32, video: bool, time_width: f32) -> Self {
        let strip_height = if video { STRIP.min(height) } else { height };
        let strip = Rect::new(0.0, height - strip_height, width, strip_height);
        let (top, h) = (strip.y, strip.height);
        let none = Rect::new(0.0, top, 0.0, h);
        // What fits beside the buttons and a seek bar of the least width.
        let fixed = GAP / 2.0 + BUTTON + BUTTON + GAP;
        let mut room = width - fixed - SEEK_MIN;
        let has_time = time_width > 0.0 && room >= time_width + GAP;
        if has_time {
            room -= time_width + GAP;
        }
        let has_volume = room >= VOLUME + GAP;
        let play = if width >= GAP / 2.0 + BUTTON { Rect::new(GAP / 2.0, top, BUTTON, h) } else { none };
        let mut x = play.x + play.width;
        let time = if has_time { Rect::new(x + GAP / 2.0, top, time_width, h) } else { none };
        if has_time {
            x = time.x + time.width + GAP / 2.0;
        }
        let right = width - GAP - if has_volume { VOLUME + GAP } else { 0.0 } - BUTTON;
        let has_mute = right >= x;
        let seek_from = x + GAP;
        let seek_to = if has_mute { right - GAP } else { width - GAP };
        let seek = if seek_to - seek_from >= SEEK_MIN / 2.0 { Rect::new(seek_from, top, seek_to - seek_from, h) } else { none };
        let mute = if has_mute { Rect::new(right, top, BUTTON, h) } else { none };
        let volume = if has_volume && has_mute { Rect::new(right + BUTTON + GAP / 2.0, top, VOLUME, h) } else { none };
        Self { strip, play, time, seek, mute, volume }
    }

    /// The part at a point of the content box, if the point is in it.
    pub fn part_at(&self, x: f32, y: f32, width: f32, height: f32) -> Option<MediaPart> {
        if x < 0.0 || y < 0.0 || x >= width || y >= height {
            return None;
        }
        if y < self.strip.y {
            return Some(MediaPart::Picture);
        }
        let within = |r: &Rect| r.width > 0.0 && x >= r.x && x < r.x + r.width;
        let middle = self.strip.y + self.strip.height / 2.0;
        let near = (y - middle).abs() <= REACH;
        Some(if within(&self.play) {
            MediaPart::Play
        } else if within(&self.mute) {
            MediaPart::Mute
        } else if near && self.seek.width > 0.0 && x >= self.seek.x - GAP / 2.0 && x < self.seek.x + self.seek.width + GAP / 2.0 {
            MediaPart::Seek
        } else if near && self.volume.width > 0.0 && x >= self.volume.x - GAP / 2.0 && x < self.volume.x + self.volume.width + GAP / 2.0 {
            MediaPart::Volume
        } else {
            MediaPart::Strip
        })
    }

    /// How far along the seek bar `x` is, 0 to 1.
    pub fn seek_fraction(&self, x: f32) -> f32 {
        fraction(&self.seek, x)
    }

    /// How far along the volume slider `x` is, 0 to 1.
    pub fn volume_fraction(&self, x: f32) -> f32 {
        fraction(&self.volume, x)
    }
}

fn fraction(line: &Rect, x: f32) -> f32 {
    if line.width <= 0.0 {
        return 0.0;
    }
    ((x - line.x) / line.width).clamp(0.0, 1.0)
}

/// A time as the controls write it: `m:ss`, or `h:mm:ss` from an hour
/// (of the time itself or of `longest`, so the position is written as
/// wide as the duration beside it).
pub fn media_time_text(seconds: f64, longest: f64) -> String {
    let whole = if seconds.is_finite() && seconds > 0.0 { seconds.floor() as u64 } else { 0 };
    let hours = longest.is_finite() && longest >= 3600.0 || whole >= 3600;
    let (h, m, s) = (whole / 3600, whole / 60 % 60, whole % 60);
    if hours { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// A line of text shaped on its own (`LayoutEngine::shape_label`): its
/// runs, each with how far it starts from the line's left, and the
/// line's size.
#[derive(Debug, Clone, Default)]
pub struct ShapedLabel {
    pub runs: Vec<(f32, f32, TextFragment)>,
    pub width: f32,
    pub height: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parts_are_in_order_and_inside() {
        let p = MediaPanel::new(640.0, 360.0, true, 80.0);
        assert_eq!((p.strip.y, p.strip.height, p.strip.width), (320.0, 40.0, 640.0));
        assert!(p.play.x < p.time.x && p.time.x + p.time.width < p.seek.x && p.seek.x + p.seek.width < p.mute.x && p.mute.x + p.mute.width <= p.volume.x);
        assert!(p.volume.x + p.volume.width <= 640.0);
        assert_eq!(p.part_at(10.0, 100.0, 640.0, 360.0), Some(MediaPart::Picture));
        assert_eq!(p.part_at(10.0, 340.0, 640.0, 360.0), Some(MediaPart::Play));
        assert_eq!(p.part_at(p.seek.x + 10.0, 340.0, 640.0, 360.0), Some(MediaPart::Seek));
        assert_eq!(p.part_at(p.seek.x + 10.0, 322.0, 640.0, 360.0), Some(MediaPart::Strip));
        assert_eq!(p.part_at(p.mute.x + 1.0, 322.0, 640.0, 360.0), Some(MediaPart::Mute));
        assert_eq!(p.part_at(p.volume.x + 1.0, 340.0, 640.0, 360.0), Some(MediaPart::Volume));
        assert_eq!(p.part_at(700.0, 340.0, 640.0, 360.0), None);
        assert_eq!(p.seek_fraction(p.seek.x), 0.0);
        assert_eq!(p.seek_fraction(p.seek.x + p.seek.width / 2.0), 0.5);
        assert_eq!(p.seek_fraction(9999.0), 1.0);
        // An audio element's controls are its whole box.
        let a = MediaPanel::new(300.0, 54.0, false, 80.0);
        assert_eq!((a.strip.y, a.strip.height), (0.0, 54.0));
        assert_eq!(a.part_at(10.0, 5.0, 300.0, 54.0), Some(MediaPart::Play));
        assert!(a.seek.width >= 40.0 && a.volume.width > 0.0 && a.time.width > 0.0, "{a:?}");
    }

    #[test]
    fn parts_that_do_not_fit_go() {
        // The volume slider first, then the time; the buttons stay.
        let p = MediaPanel::new(230.0, 100.0, true, 80.0);
        assert!(p.volume.width == 0.0 && p.time.width > 0.0 && p.mute.width > 0.0 && p.seek.width > 0.0, "{p:?}");
        let p = MediaPanel::new(150.0, 100.0, true, 80.0);
        assert!(p.volume.width == 0.0 && p.time.width == 0.0 && p.mute.width > 0.0 && p.seek.width > 0.0, "{p:?}");
        let p = MediaPanel::new(60.0, 30.0, true, 80.0);
        assert!(p.play.width > 0.0 && p.strip.height == 30.0, "{p:?}");
    }

    #[test]
    fn times_are_written_like_a_clock() {
        assert_eq!(media_time_text(0.0, 10.0), "0:00");
        assert_eq!(media_time_text(75.9, 100.0), "1:15");
        assert_eq!(media_time_text(75.0, 4000.0), "0:01:15");
        assert_eq!(media_time_text(3725.0, 4000.0), "1:02:05");
        assert_eq!(media_time_text(f64::NAN, f64::NAN), "0:00");
    }
}
