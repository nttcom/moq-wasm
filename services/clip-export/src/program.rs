//! The highlight the editor asks for: segments of cameras' `full` tracks,
//! each with its speed, zoom and transition, and the graphics drawn over all
//! of them.

use moqt::object::Location;
use serde::Deserialize;

/// A location of a camera's track, as the editor shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) struct ClipPoint {
    pub(crate) group: u64,
    pub(crate) object: u64,
}

impl From<ClipPoint> for Location {
    fn from(point: ClipPoint) -> Self {
        Location {
            group_id: point.group,
            object_id: point.object,
        }
    }
}

/// An area of the source picture in fractions of its width and height.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub(crate) struct Rect {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

impl Rect {
    pub(crate) const WHOLE: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    /// The rect `progress` of the way from `self` to `to`.
    pub(crate) fn towards(self, to: Rect, progress: f64) -> Rect {
        let step = |from: f64, to: f64| from + (to - from) * progress;
        Rect {
            x: step(self.x, to.x),
            y: step(self.y, to.y),
            width: step(self.width, to.width),
            height: step(self.height, to.height),
        }
    }
}

/// The source area shown over the segment, moving from `from` at its first
/// frame to `to` at its last.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub(crate) struct Zoom {
    pub(crate) from: Rect,
    pub(crate) to: Rect,
}

/// How a segment follows the one before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Transition {
    #[default]
    Cut,
    /// The last `frames` of the previous segment fade into the first
    /// `frames` of this one, which overlap.
    Crossfade { frames: usize },
    /// The picture fades to white over the last `frames / 2` frames of the
    /// previous segment and back over the first `frames / 2` of this one.
    Flash { frames: usize },
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Segment {
    /// The camera broadcast's namespace, `/`-joined.
    pub(crate) camera: String,
    /// The first and the last frame, both included.
    pub(crate) start: ClipPoint,
    pub(crate) end: ClipPoint,
    /// 1 plays the frames as captured; 0.5 shows each twice.
    #[serde(default = "normal_speed")]
    pub(crate) speed: f64,
    #[serde(default)]
    pub(crate) zoom: Option<Zoom>,
    #[serde(default)]
    pub(crate) transition: Transition,
}

fn normal_speed() -> f64 {
    1.0
}

/// A graphic at `x`, `y` of the 1920x1080 output, as `width * height`
/// straight-alpha RGBA pixels in Base64.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Overlay {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) rgba: String,
}

/// `POST /clips`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Program {
    pub(crate) segments: Vec<Segment>,
    #[serde(default)]
    pub(crate) overlays: Vec<Overlay>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_program_with_defaults() {
        // Arrange
        let json = r#"{"segments":[
            {"camera":"anon/rtp/live/cam1","start":{"group":5,"object":0},"end":{"group":6,"object":29}},
            {"camera":"anon/rtp/live/cam2","start":{"group":5,"object":3},"end":{"group":5,"object":20},
             "speed":0.5,"transition":{"kind":"crossfade","frames":15},
             "zoom":{"from":{"x":0,"y":0,"width":1,"height":1},"to":{"x":0.25,"y":0.25,"width":0.5,"height":0.5}}}
        ]}"#;

        // Act
        let program: Program = serde_json::from_str(json).unwrap();

        // Assert
        assert_eq!(program.segments[0].speed, 1.0);
        assert_eq!(program.segments[0].transition, Transition::Cut);
        assert_eq!(
            program.segments[1].transition,
            Transition::Crossfade { frames: 15 }
        );
        assert!(program.overlays.is_empty());
    }

    #[test]
    fn moves_a_rect_towards_another() {
        // Act
        let halfway = Rect::WHOLE.towards(
            Rect {
                x: 0.5,
                y: 0.5,
                width: 0.5,
                height: 0.5,
            },
            0.5,
        );

        // Assert
        assert_eq!(
            halfway,
            Rect {
                x: 0.25,
                y: 0.25,
                width: 0.75,
                height: 0.75
            }
        );
    }
}
