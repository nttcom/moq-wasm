pub(crate) const DEVICE_ACTION_NS: &str = "http://www.onvif.org/ver10/device/wsdl";
pub(crate) const MEDIA_ACTION_NS: &str = "http://www.onvif.org/ver10/media/wsdl";
pub(crate) const PTZ_ACTION_NS: &str = "http://www.onvif.org/ver20/ptz/wsdl";
pub(crate) const TT_NS: &str = "http://www.onvif.org/ver10/schema";

pub(crate) const PAN_TILT_POSITION_SPACE: &str =
    "http://www.onvif.org/ver10/tptz/PanTiltSpaces/PositionGenericSpace";
pub(crate) const ZOOM_POSITION_SPACE: &str =
    "http://www.onvif.org/ver10/tptz/ZoomSpaces/PositionGenericSpace";
pub(crate) const PAN_TILT_TRANSLATION_SPACE: &str =
    "http://www.onvif.org/ver10/tptz/PanTiltSpaces/TranslationGenericSpace";
pub(crate) const ZOOM_TRANSLATION_SPACE: &str =
    "http://www.onvif.org/ver10/tptz/ZoomSpaces/TranslationGenericSpace";
pub(crate) const PAN_TILT_VELOCITY_SPACE: &str =
    "http://www.onvif.org/ver10/tptz/PanTiltSpaces/VelocityGenericSpace";
pub(crate) const ZOOM_VELOCITY_SPACE: &str =
    "http://www.onvif.org/ver10/tptz/ZoomSpaces/VelocityGenericSpace";
pub(crate) const PAN_TILT_SPEED_SPACE: &str =
    "http://www.onvif.org/ver10/tptz/PanTiltSpaces/GenericSpeedSpace";
pub(crate) const ZOOM_SPEED_SPACE: &str =
    "http://www.onvif.org/ver10/tptz/ZoomSpaces/ZoomGenericSpeedSpace";

pub(crate) struct OnvifRequest {
    pub(crate) namespace: &'static str,
    pub(crate) operation: &'static str,
    pub(crate) body: String,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct PtzVector {
    pub(crate) pan: f32,
    pub(crate) tilt: f32,
    /// `None` leaves Zoom out of the request, which ONVIF's PTZVector and
    /// PTZSpeed allow.
    pub(crate) zoom: Option<f32>,
}

#[derive(Clone, Copy)]
pub(crate) struct PtzSpaces<'a> {
    pub(crate) pan_tilt: Option<&'a str>,
    pub(crate) zoom: Option<&'a str>,
}

impl PtzSpaces<'_> {
    pub(crate) fn or(self, fallback: Self) -> Self {
        Self {
            pan_tilt: self.pan_tilt.or(fallback.pan_tilt),
            zoom: self.zoom.or(fallback.zoom),
        }
    }
}

pub(crate) fn get_services() -> OnvifRequest {
    build(
        DEVICE_ACTION_NS,
        "GetServices",
        format!(
            r#"<GetServices xmlns="{DEVICE_ACTION_NS}"><IncludeCapability>false</IncludeCapability></GetServices>"#
        ),
    )
}

pub(crate) fn get_capabilities() -> OnvifRequest {
    build(
        DEVICE_ACTION_NS,
        "GetCapabilities",
        format!(
            r#"<GetCapabilities xmlns="{DEVICE_ACTION_NS}"><Category>All</Category></GetCapabilities>"#
        ),
    )
}

pub(crate) fn get_profiles() -> OnvifRequest {
    build(
        MEDIA_ACTION_NS,
        "GetProfiles",
        format!(r#"<GetProfiles xmlns="{MEDIA_ACTION_NS}"/>"#),
    )
}

pub(crate) fn get_stream_uri(profile_token: &str) -> OnvifRequest {
    build(
        MEDIA_ACTION_NS,
        "GetStreamUri",
        format!(
            r#"<GetStreamUri xmlns="{MEDIA_ACTION_NS}"><StreamSetup><Stream>RTP-Unicast</Stream><Transport><Protocol>RTSP</Protocol></Transport></StreamSetup><ProfileToken>{profile_token}</ProfileToken></GetStreamUri>"#
        ),
    )
}

pub(crate) fn get_configurations() -> OnvifRequest {
    build(
        PTZ_ACTION_NS,
        "GetConfigurations",
        format!(r#"<GetConfigurations xmlns="{PTZ_ACTION_NS}"/>"#),
    )
}

pub(crate) fn get_configuration_options(token: &str) -> OnvifRequest {
    build(
        PTZ_ACTION_NS,
        "GetConfigurationOptions",
        format!(
            r#"<GetConfigurationOptions xmlns="{PTZ_ACTION_NS}"><ConfigurationToken>{token}</ConfigurationToken></GetConfigurationOptions>"#
        ),
    )
}

pub(crate) fn absolute_move(
    profile: &str,
    position: PtzVector,
    speed: f32,
    spaces: PtzSpaces<'_>,
    speed_spaces: PtzSpaces<'_>,
) -> OnvifRequest {
    let position_zoom = position.zoom;
    let position = vector_elements(
        position,
        spaces.pan_tilt.unwrap_or(PAN_TILT_POSITION_SPACE),
        spaces.zoom.unwrap_or(ZOOM_POSITION_SPACE),
    );
    let speed = speed_elements(speed, position_zoom.is_some(), speed_spaces);
    build(
        PTZ_ACTION_NS,
        "AbsoluteMove",
        format!(
            r#"<AbsoluteMove xmlns="{PTZ_ACTION_NS}"><ProfileToken>{profile}</ProfileToken><Position>{position}</Position><Speed>{speed}</Speed></AbsoluteMove>"#
        ),
    )
}

pub(crate) fn relative_move(
    profile: &str,
    translation: PtzVector,
    speed: f32,
    spaces: PtzSpaces<'_>,
    speed_spaces: PtzSpaces<'_>,
) -> OnvifRequest {
    let translation_zoom = translation.zoom;
    let translation = vector_elements(
        translation,
        spaces.pan_tilt.unwrap_or(PAN_TILT_TRANSLATION_SPACE),
        spaces.zoom.unwrap_or(ZOOM_TRANSLATION_SPACE),
    );
    let speed = speed_elements(speed, translation_zoom.is_some(), speed_spaces);
    build(
        PTZ_ACTION_NS,
        "RelativeMove",
        format!(
            r#"<RelativeMove xmlns="{PTZ_ACTION_NS}"><ProfileToken>{profile}</ProfileToken><Translation>{translation}</Translation><Speed>{speed}</Speed></RelativeMove>"#
        ),
    )
}

pub(crate) fn continuous_move(
    profile: &str,
    velocity: PtzVector,
    spaces: PtzSpaces<'_>,
) -> OnvifRequest {
    let velocity = vector_elements(
        velocity,
        spaces.pan_tilt.unwrap_or(PAN_TILT_VELOCITY_SPACE),
        spaces.zoom.unwrap_or(ZOOM_VELOCITY_SPACE),
    );
    build(
        PTZ_ACTION_NS,
        "ContinuousMove",
        format!(
            r#"<ContinuousMove xmlns="{PTZ_ACTION_NS}"><ProfileToken>{profile}</ProfileToken><Velocity>{velocity}</Velocity></ContinuousMove>"#
        ),
    )
}

pub(crate) fn stop(profile: &str) -> OnvifRequest {
    build(
        PTZ_ACTION_NS,
        "Stop",
        format!(
            r#"<Stop xmlns="{PTZ_ACTION_NS}"><ProfileToken>{profile}</ProfileToken><PanTilt>true</PanTilt><Zoom>true</Zoom></Stop>"#
        ),
    )
}

fn build(namespace: &'static str, operation: &'static str, body: String) -> OnvifRequest {
    OnvifRequest {
        namespace,
        operation,
        body,
    }
}

fn vector_elements(vector: PtzVector, pan_tilt_space: &str, zoom_space: &str) -> String {
    let pan_tilt = pan_tilt_element(vector.pan, vector.tilt, pan_tilt_space);
    let zoom = vector.zoom.map(|zoom| zoom_element(zoom, zoom_space));
    pan_tilt + &zoom.unwrap_or_default()
}

fn speed_elements(speed: f32, zooms: bool, spaces: PtzSpaces<'_>) -> String {
    let speed = format_float(speed);
    let pan_tilt_space = spaces.pan_tilt.unwrap_or(PAN_TILT_SPEED_SPACE);
    let zoom_space = spaces.zoom.unwrap_or(ZOOM_SPEED_SPACE);
    let pan_tilt =
        format!(r#"<PanTilt x="{speed}" y="{speed}" xmlns="{TT_NS}" space="{pan_tilt_space}"/>"#);
    if !zooms {
        return pan_tilt;
    }
    format!(r#"{pan_tilt}<Zoom x="{speed}" xmlns="{TT_NS}" space="{zoom_space}"/>"#)
}

fn pan_tilt_element(pan: f32, tilt: f32, space: &str) -> String {
    let pan = format_float(pan);
    let tilt = format_float(tilt);
    format!(r#"<PanTilt x="{pan}" y="{tilt}" xmlns="{TT_NS}" space="{space}"></PanTilt>"#)
}

fn zoom_element(zoom: f32, space: &str) -> String {
    let zoom = format_float(zoom);
    format!(r#"<Zoom x="{zoom}" xmlns="{TT_NS}" space="{space}"></Zoom>"#)
}

fn format_float(value: f32) -> String {
    let normalized = if value.abs() < f32::EPSILON {
        0.0
    } else {
        value
    };
    format!("{:.3}", normalized)
}
