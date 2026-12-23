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
    pub(crate) zoom: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct PtzMoveSpaces<'a> {
    pub(crate) pan_tilt: Option<&'a str>,
    pub(crate) zoom: Option<&'a str>,
    pub(crate) pan_tilt_speed: Option<&'a str>,
    pub(crate) zoom_speed: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(crate) struct PtzVelocitySpaces<'a> {
    pub(crate) pan_tilt: Option<&'a str>,
    pub(crate) zoom: Option<&'a str>,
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
    spaces: PtzMoveSpaces<'_>,
) -> OnvifRequest {
    move_request(
        "AbsoluteMove",
        "Position",
        profile,
        position,
        speed,
        spaces,
        PAN_TILT_POSITION_SPACE,
        ZOOM_POSITION_SPACE,
    )
}

pub(crate) fn relative_move(
    profile: &str,
    translation: PtzVector,
    speed: f32,
    spaces: PtzMoveSpaces<'_>,
) -> OnvifRequest {
    move_request(
        "RelativeMove",
        "Translation",
        profile,
        translation,
        speed,
        spaces,
        PAN_TILT_TRANSLATION_SPACE,
        ZOOM_TRANSLATION_SPACE,
    )
}

#[allow(clippy::too_many_arguments)]
fn move_request(
    operation: &'static str,
    element: &str,
    profile: &str,
    vector: PtzVector,
    speed: f32,
    spaces: PtzMoveSpaces<'_>,
    default_pan_tilt_space: &str,
    default_zoom_space: &str,
) -> OnvifRequest {
    let elements = vector_elements(
        vector,
        spaces.pan_tilt.unwrap_or(default_pan_tilt_space),
        spaces.zoom.unwrap_or(default_zoom_space),
    );
    let speed = speed_elements(speed, spaces);
    build(
        PTZ_ACTION_NS,
        operation,
        format!(
            r#"<{operation} xmlns="{PTZ_ACTION_NS}"><ProfileToken>{profile}</ProfileToken><{element}>{elements}</{element}><Speed>{speed}</Speed></{operation}>"#
        ),
    )
}

pub(crate) fn continuous_move(
    profile: &str,
    velocity: PtzVector,
    spaces: PtzVelocitySpaces<'_>,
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
    format!(
        "{}{}",
        pan_tilt_element(vector.pan, vector.tilt, pan_tilt_space),
        zoom_element(vector.zoom, zoom_space)
    )
}

fn speed_elements(speed: f32, spaces: PtzMoveSpaces<'_>) -> String {
    let speed = format_float(speed);
    let pan_tilt_space = spaces.pan_tilt_speed.unwrap_or(PAN_TILT_SPEED_SPACE);
    let zoom_space = spaces.zoom_speed.unwrap_or(ZOOM_SPEED_SPACE);
    format!(
        r#"<PanTilt x="{speed}" y="{speed}" xmlns="{TT_NS}" space="{pan_tilt_space}"/><Zoom x="{speed}" xmlns="{TT_NS}" space="{zoom_space}"/>"#
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_requests_use_their_operation_element_and_default_spaces() {
        // Arrange
        let vector = PtzVector {
            pan: 0.5,
            tilt: 0.25,
            zoom: 1.0,
        };
        let spaces = PtzMoveSpaces {
            pan_tilt: None,
            zoom: None,
            pan_tilt_speed: None,
            zoom_speed: None,
        };

        // Act
        let absolute = absolute_move("profile-1", vector, 0.5, spaces);
        let relative = relative_move("profile-1", vector, 0.5, spaces);

        // Assert
        assert_eq!(
            absolute.body,
            format!(
                r#"<AbsoluteMove xmlns="{PTZ_ACTION_NS}"><ProfileToken>profile-1</ProfileToken><Position><PanTilt x="0.500" y="0.250" xmlns="{TT_NS}" space="{PAN_TILT_POSITION_SPACE}"></PanTilt><Zoom x="1.000" xmlns="{TT_NS}" space="{ZOOM_POSITION_SPACE}"></Zoom></Position><Speed><PanTilt x="0.500" y="0.500" xmlns="{TT_NS}" space="{PAN_TILT_SPEED_SPACE}"/><Zoom x="0.500" xmlns="{TT_NS}" space="{ZOOM_SPEED_SPACE}"/></Speed></AbsoluteMove>"#
            )
        );
        assert_eq!(
            relative.body,
            format!(
                r#"<RelativeMove xmlns="{PTZ_ACTION_NS}"><ProfileToken>profile-1</ProfileToken><Translation><PanTilt x="0.500" y="0.250" xmlns="{TT_NS}" space="{PAN_TILT_TRANSLATION_SPACE}"></PanTilt><Zoom x="1.000" xmlns="{TT_NS}" space="{ZOOM_TRANSLATION_SPACE}"></Zoom></Translation><Speed><PanTilt x="0.500" y="0.500" xmlns="{TT_NS}" space="{PAN_TILT_SPEED_SPACE}"/><Zoom x="0.500" xmlns="{TT_NS}" space="{ZOOM_SPEED_SPACE}"/></Speed></RelativeMove>"#
            )
        );
    }
}
