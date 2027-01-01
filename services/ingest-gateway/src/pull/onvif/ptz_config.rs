use crate::pull::onvif::onvif_requests::{
    PtzSpaces, PtzVector, ZOOM_TRANSLATION_SPACE, ZOOM_VELOCITY_SPACE,
};
use roxmltree::{Document, Node};

#[derive(Clone, Copy, Debug)]
pub(crate) struct AxisRange {
    pub(crate) min: f32,
    pub(crate) max: f32,
}

impl AxisRange {
    pub(crate) fn new(min: f32, max: f32) -> Self {
        let (min, max) = if min <= max { (min, max) } else { (max, min) };
        Self { min, max }
    }

    pub(crate) fn clamp(self, value: f32) -> f32 {
        value.clamp(self.min, self.max)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PanTiltRange {
    pub(crate) uri: Option<String>,
    pub(crate) x: AxisRange,
    pub(crate) y: AxisRange,
}

#[derive(Clone, Debug)]
pub(crate) struct ZoomRange {
    pub(crate) uri: Option<String>,
    pub(crate) x: AxisRange,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Axes {
    pub(crate) pan_tilt: Option<PanTiltRange>,
    pub(crate) zoom: Option<ZoomRange>,
    /// The generic zoom space, when the configuration says the camera zooms
    /// with this move type.
    configured_zoom: Option<ZoomRange>,
    /// The camera listed its spaces, and neither they nor its configuration
    /// name a zoom space for this move type.
    zoomless: bool,
}

impl Axes {
    /// Clamps to `fallback`'s range on an axis this one has no range for. Zoom
    /// is `None` for a move type the camera is known not to zoom with.
    pub(crate) fn clamp(&self, vector: PtzVector, fallback: &Self) -> PtzVector {
        let pan_tilt = self.pan_tilt.as_ref().or(fallback.pan_tilt.as_ref());
        let zoom = self.zoom.as_ref().or(fallback.zoom.as_ref());
        let default_axis = AxisRange::new(-1.0, 1.0);
        let (pan, tilt) = pan_tilt.map_or((default_axis, default_axis), |range| (range.x, range.y));
        let zoom = zoom.map_or(AxisRange::new(0.0, 1.0), |range| range.x);
        PtzVector {
            pan: pan.clamp(vector.pan),
            tilt: tilt.clamp(vector.tilt),
            zoom: (!self.zoomless).then(|| zoom.clamp(vector.zoom.unwrap_or_default())),
        }
    }

    pub(crate) fn spaces(&self) -> PtzSpaces<'_> {
        PtzSpaces {
            pan_tilt: self
                .pan_tilt
                .as_ref()
                .and_then(|range| range.uri.as_deref()),
            zoom: self.zoom.as_ref().and_then(|range| range.uri.as_deref()),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PtzRange {
    pub(crate) absolute: Axes,
    pub(crate) relative: Axes,
    pub(crate) continuous: Axes,
    pub(crate) speed: Axes,
}

impl PtzRange {
    pub(crate) fn speed_range(&self) -> AxisRange {
        if let Some(range) = &self.speed.pan_tilt {
            let min = range.x.min.min(range.y.min);
            let max = range.x.max.max(range.y.max);
            return AxisRange::new(min, max);
        }
        if let Some(range) = &self.speed.zoom {
            return range.x;
        }
        AxisRange::new(0.0, 1.0)
    }
}

pub(crate) fn extract_tokens(body: &str) -> Vec<String> {
    let Ok(doc) = Document::parse(body) else {
        return Vec::new();
    };
    doc.descendants()
        .filter(|node| has_tag(*node, "PTZConfiguration"))
        .filter_map(|node| node.attribute("token").map(str::to_string))
        .collect()
}

pub(crate) fn extract_range_from_config(body: &str, token: &str) -> PtzRange {
    let Ok(doc) = Document::parse(body) else {
        return PtzRange::default();
    };
    let Some(config) = doc
        .descendants()
        .find(|node| has_tag(*node, "PTZConfiguration") && node.attribute("token") == Some(token))
    else {
        return PtzRange::default();
    };
    let mut range = PtzRange::default();
    range.absolute.pan_tilt = pan_tilt_limits(config);
    // The configuration only says which move types zoom: its default space may
    // be in a unit of the camera's own, and disabled limits are infinite.
    let named = |tag| find_text(config, tag).is_some();
    let limited = config.descendants().any(|node| has_tag(node, "ZoomLimits"));
    range.absolute.configured_zoom =
        (limited || named("DefaultAbsoluteZoomPositionSpace")).then(|| generic_zoom(None, 0.0));
    range.relative.configured_zoom = named("DefaultRelativeZoomTranslationSpace")
        .then(|| generic_zoom(Some(ZOOM_TRANSLATION_SPACE), -1.0));
    range.continuous.configured_zoom = named("DefaultContinuousZoomVelocitySpace")
        .then(|| generic_zoom(Some(ZOOM_VELOCITY_SPACE), -1.0));
    tracing::debug!(ptz_limits = ?range.absolute.pan_tilt, "PTZ pan/tilt limits read");
    range
}

pub(crate) fn update_range_from_options(mut range: PtzRange, body: &str) -> PtzRange {
    let Ok(doc) = Document::parse(body) else {
        return range;
    };
    let Some(options) = doc
        .descendants()
        .find(|node| has_tag(*node, "PTZConfigurationOptions"))
    else {
        return range;
    };
    let Some(spaces) = options.descendants().find(|node| has_tag(*node, "Spaces")) else {
        return range;
    };
    for space in spaces.children().filter(|node| node.is_element()) {
        match space.tag_name().name() {
            "AbsolutePanTiltPositionSpace" => set_pan_tilt(&mut range.absolute.pan_tilt, space),
            "AbsoluteZoomPositionSpace" => set_zoom(&mut range.absolute.zoom, space),
            "RelativePanTiltTranslationSpace" => set_pan_tilt(&mut range.relative.pan_tilt, space),
            "RelativeZoomTranslationSpace" => set_zoom(&mut range.relative.zoom, space),
            "ContinuousPanTiltVelocitySpace" => set_pan_tilt(&mut range.continuous.pan_tilt, space),
            "ContinuousZoomVelocitySpace" => set_zoom(&mut range.continuous.zoom, space),
            "PanTiltSpeedSpace" => set_pan_tilt(&mut range.speed.pan_tilt, space),
            "ZoomSpeedSpace" => set_zoom(&mut range.speed.zoom, space),
            _ => {}
        }
    }
    // An empty list says nothing about what the camera can do.
    if spaces.children().any(|node| node.is_element()) {
        for (axes, zoom_space) in [
            (&mut range.absolute, "AbsoluteZoomPositionSpace"),
            (&mut range.relative, "RelativeZoomTranslationSpace"),
            (&mut range.continuous, "ContinuousZoomVelocitySpace"),
        ] {
            axes.zoom = axes.zoom.take().or_else(|| axes.configured_zoom.take());
            // A listed space whose range cannot be read is not an absent one.
            axes.zoomless =
                axes.zoom.is_none() && !spaces.children().any(|node| has_tag(node, zoom_space));
        }
    }
    range
}

fn pan_tilt_limits(config: Node) -> Option<PanTiltRange> {
    let limits = config
        .descendants()
        .find(|node| has_tag(*node, "PanTiltLimits"))?;
    parse_pan_tilt_space(limits.descendants().find(|node| has_tag(*node, "Range"))?)
}

/// A generic zoom space with its range (ONVIF PTZ §5.7), which ends at 1.
/// Absolute zoom takes no `uri`: relative and continuous moves borrow the
/// absolute URI, and `absolute_move` names the generic space itself.
fn generic_zoom(uri: Option<&str>, min: f32) -> ZoomRange {
    ZoomRange {
        uri: uri.map(str::to_string),
        x: AxisRange::new(min, 1.0),
    }
}

fn set_pan_tilt(slot: &mut Option<PanTiltRange>, space: Node) {
    if let Some(parsed) = parse_pan_tilt_space(space) {
        *slot = Some(parsed);
    }
}

fn set_zoom(slot: &mut Option<ZoomRange>, space: Node) {
    if let Some(parsed) = parse_zoom_space(space) {
        *slot = Some(parsed);
    }
}

fn parse_pan_tilt_space(space: Node) -> Option<PanTiltRange> {
    let uri = find_text(space, "URI");
    let x_range = space.descendants().find(|node| has_tag(*node, "XRange"))?;
    let y_range = space.descendants().find(|node| has_tag(*node, "YRange"))?;
    let x = parse_axis_range(x_range)?;
    let y = parse_axis_range(y_range)?;
    Some(PanTiltRange { uri, x, y })
}

fn parse_zoom_space(space: Node) -> Option<ZoomRange> {
    let uri = find_text(space, "URI");
    let x_range = space.descendants().find(|node| has_tag(*node, "XRange"))?;
    let x = parse_axis_range(x_range)?;
    Some(ZoomRange { uri, x })
}

fn parse_axis_range(range: Node) -> Option<AxisRange> {
    let min = parse_f32(find_text(range, "Min")?.as_str())?;
    let max = parse_f32(find_text(range, "Max")?.as_str())?;
    Some(AxisRange::new(min, max))
}

fn parse_f32(value: &str) -> Option<f32> {
    value.trim().parse::<f32>().ok()
}

pub(crate) fn find_text(node: Node, tag: &str) -> Option<String> {
    node.descendants()
        .find(|child| has_tag(*child, tag))
        .and_then(|child| child.text())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn has_tag(node: Node, tag: &str) -> bool {
    node.is_element() && node.tag_name().name() == tag
}
