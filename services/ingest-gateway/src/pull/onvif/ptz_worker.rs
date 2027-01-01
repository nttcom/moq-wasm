use crate::pull::onvif::app_config::Target;
use crate::pull::onvif::onvif_client::OnvifClient;
use crate::pull::onvif::onvif_requests::{self, OnvifRequest, PtzVector};
use crate::pull::onvif::ptz_config::PtzRange;
use crate::pull::onvif::soap_client;
use serde::Deserialize;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Command {
    Absolute {
        pan: f32,
        tilt: f32,
        zoom: f32,
        speed: f32,
    },
    Relative {
        pan: f32,
        tilt: f32,
        zoom: f32,
        speed: f32,
    },
    Continuous {
        pan: f32,
        tilt: f32,
        zoom: f32,
        speed: f32,
    },
    Stop,
    Center {
        speed: f32,
    },
}
pub(crate) fn spawn(target: Target) -> Sender<Command> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || run_worker(target, rx));
    tx
}
fn run_worker(target: Target, rx: Receiver<Command>) {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => return tracing::warn!(error = %err, "PTZ worker runtime not started"),
    };
    let client = match soap_client::build(&target) {
        Ok(client) => client,
        Err(err) => return tracing::warn!(error = %err, "PTZ SOAP client not built"),
    };
    let onvif = match runtime.block_on(OnvifClient::initialize(client, target)) {
        Ok(onvif) => onvif,
        Err(err) => return tracing::warn!(error = %err, "PTZ ONVIF client not initialized"),
    };
    let range = onvif.ptz_range();
    let mut position = absolute_position(PtzVector::default(), &range);
    for command in rx {
        let request = ptz_request(command, &range, &mut position, onvif.profile_token());
        if let Err(err) = runtime.block_on(onvif.send_ptz(&request)) {
            tracing::warn!(error = %err, "PTZ command failed");
        }
    }
}

fn ptz_request(
    command: Command,
    range: &PtzRange,
    position: &mut PtzVector,
    profile: &str,
) -> OnvifRequest {
    let speed_range = range.speed_range();
    let (spaces, speed_spaces) = (range.absolute.spaces(), range.speed.spaces());
    match command {
        Command::Absolute {
            pan,
            tilt,
            zoom,
            speed,
        } => {
            let zoom = Some(zoom);
            *position = absolute_position(PtzVector { pan, tilt, zoom }, range);
            let speed = speed_range.clamp(speed);
            onvif_requests::absolute_move(profile, *position, speed, spaces, speed_spaces)
        }
        Command::Relative {
            pan,
            tilt,
            zoom,
            speed,
        } => {
            let zoom = Some(zoom);
            let translation = range
                .relative
                .clamp(PtzVector { pan, tilt, zoom }, &range.absolute);
            let moved = PtzVector {
                pan: position.pan + translation.pan,
                tilt: position.tilt + translation.tilt,
                zoom: Some(
                    position.zoom.unwrap_or_default() + translation.zoom.unwrap_or_default(),
                ),
            };
            *position = absolute_position(moved, range);
            let speed = speed_range.clamp(speed);
            let spaces = range.relative.spaces().or(spaces);
            onvif_requests::relative_move(profile, translation, speed, spaces, speed_spaces)
        }
        Command::Continuous {
            pan,
            tilt,
            zoom,
            speed,
        } => {
            let speed = speed_range.clamp(speed);
            let velocity = PtzVector {
                pan: pan * speed,
                tilt: tilt * speed,
                zoom: Some(zoom * speed),
            };
            let velocity = range.continuous.clamp(velocity, &range.absolute);
            let spaces = range.continuous.spaces().or(spaces);
            onvif_requests::continuous_move(profile, velocity, spaces)
        }
        Command::Stop => onvif_requests::stop(profile),
        Command::Center { speed } => {
            let centered = PtzVector {
                zoom: position.zoom,
                ..PtzVector::default()
            };
            *position = absolute_position(centered, range);
            let speed = speed_range.clamp(speed);
            onvif_requests::absolute_move(profile, *position, speed, spaces, speed_spaces)
        }
    }
}

fn absolute_position(vector: PtzVector, range: &PtzRange) -> PtzVector {
    range.absolute.clamp(vector, &range.absolute)
}

#[cfg(test)]
mod tests {
    use roxmltree::Document;

    use super::*;
    use crate::pull::onvif::ptz_config;

    const CONFIGURATIONS: &str = r#"<GetConfigurationsResponse>
        <PTZConfiguration token="other">
            <PanTiltLimits><Range>
                <URI>space:other-pt</URI>
                <XRange><Min>-100</Min><Max>100</Max></XRange>
                <YRange><Min>-100</Min><Max>100</Max></YRange>
            </Range></PanTiltLimits>
        </PTZConfiguration>
        <PTZConfiguration token="main">
            <NodeToken>node</NodeToken>
            <DefaultAbsolutePantTiltPositionSpace>space:default-pt</DefaultAbsolutePantTiltPositionSpace>
            <DefaultPTZSpeed><PanTilt x="0.5" y="0.5" space="space:default-speed"/></DefaultPTZSpeed>
            <DefaultPTZTimeout>PT10S</DefaultPTZTimeout>
            <PanTiltLimits><Range>
                <URI>space:config-pt</URI>
                <XRange><Min>-7</Min><Max>7</Max></XRange>
                <YRange><Min>-6</Min><Max>6</Max></YRange>
            </Range></PanTiltLimits>
        </PTZConfiguration>
    </GetConfigurationsResponse>"#;

    fn pan_tilt(tag: &str, uri: &str, x: [f32; 2], y: [f32; 2]) -> String {
        let ([x_min, x_max], [y_min, y_max]) = (x, y);
        format!(
            "<{tag}><URI>{uri}</URI><XRange><Min>{x_min}</Min><Max>{x_max}</Max></XRange><YRange><Min>{y_min}</Min><Max>{y_max}</Max></YRange></{tag}>"
        )
    }

    fn zoom(tag: &str, uri: &str, [min, max]: [f32; 2]) -> String {
        format!("<{tag}><URI>{uri}</URI><XRange><Min>{min}</Min><Max>{max}</Max></XRange></{tag}>")
    }

    /// The ranges the worker gets from a camera with `CONFIGURATIONS` and these option spaces.
    fn camera(spaces: &[String]) -> PtzRange {
        configured_camera(CONFIGURATIONS, spaces)
    }

    fn configured_camera(configurations: &str, spaces: &[String]) -> PtzRange {
        let range = ptz_config::extract_range_from_config(configurations, "main");
        let options = format!(
            "<GetConfigurationOptionsResponse><PTZConfigurationOptions><Spaces>{}</Spaces></PTZConfigurationOptions></GetConfigurationOptionsResponse>",
            spaces.concat()
        );
        ptz_config::update_range_from_options(range, &options)
    }

    fn absolute_pan_tilt() -> String {
        let tag = "AbsolutePanTiltPositionSpace";
        pan_tilt(tag, "space:abs-pt", [-10.0, 10.0], [-5.0, 5.0])
    }

    fn absolute_zoom() -> String {
        zoom("AbsoluteZoomPositionSpace", "space:abs-z", [1.0, 9.0])
    }

    fn relative_pan_tilt(uri: &str) -> String {
        let tag = "RelativePanTiltTranslationSpace";
        pan_tilt(tag, uri, [-4.0, 4.0], [-3.0, 3.0])
    }

    fn relative_zoom(uri: &str) -> String {
        zoom("RelativeZoomTranslationSpace", uri, [-2.0, 2.0])
    }

    fn continuous_pan_tilt(uri: &str) -> String {
        let tag = "ContinuousPanTiltVelocitySpace";
        pan_tilt(tag, uri, [-0.6, 0.6], [-0.4, 0.4])
    }

    fn continuous_zoom(uri: &str) -> String {
        zoom("ContinuousZoomVelocitySpace", uri, [-0.3, 0.3])
    }

    /// Speeds from 0.1 to 0.8: the union of both axes.
    fn pan_tilt_speed() -> String {
        pan_tilt(
            "PanTiltSpeedSpace",
            "space:speed-pt",
            [0.2, 0.8],
            [0.1, 0.6],
        )
    }

    fn zoom_speed() -> String {
        zoom("ZoomSpeedSpace", "space:speed-z", [0.3, 0.7])
    }

    fn full_camera() -> PtzRange {
        camera(&[
            absolute_pan_tilt(),
            absolute_zoom(),
            relative_pan_tilt("space:rel-pt"),
            relative_zoom("space:rel-z"),
            continuous_pan_tilt("space:cont-pt"),
            continuous_zoom("space:cont-z"),
            pan_tilt_speed(),
            zoom_speed(),
        ])
    }

    /// A camera that reports neither limits nor option spaces.
    fn bare_camera() -> PtzRange {
        let range = ptz_config::extract_range_from_config("<Empty/>", "main");
        ptz_config::update_range_from_options(range, "<Empty/>")
    }

    fn absolute(value: f32, speed: f32) -> Command {
        Command::Absolute {
            pan: value,
            tilt: value,
            zoom: value,
            speed,
        }
    }

    fn relative(value: f32, speed: f32) -> Command {
        Command::Relative {
            pan: value,
            tilt: value,
            zoom: value,
            speed,
        }
    }

    fn continuous(value: f32, speed: f32) -> Command {
        Command::Continuous {
            pan: value,
            tilt: value,
            zoom: value,
            speed,
        }
    }

    fn send(range: &PtzRange, position: &mut PtzVector, command: Command) -> OnvifRequest {
        ptz_request(command, range, position, "profile-1")
    }

    /// One line per `PanTilt` and `Zoom` element: its parent, its values and its space.
    fn elements(request: &OnvifRequest) -> Vec<String> {
        let document = Document::parse(&request.body).unwrap();
        document
            .descendants()
            .filter(|node| matches!(node.tag_name().name(), "PanTilt" | "Zoom"))
            .map(|node| {
                let mut line = node.parent_element().unwrap().tag_name().name().to_string();
                for name in ["x", "y", "space"] {
                    if let Some(value) = node.attribute(name) {
                        line.push(' ');
                        line.push_str(&value.replace("http://www.onvif.org/ver10/tptz/", "onvif:"));
                    }
                }
                line
            })
            .collect()
    }

    fn assert_moves(range: &PtzRange, cases: &[(Command, &[&str])]) {
        for (command, expected) in cases {
            let request = send(range, &mut PtzVector::default(), *command);
            assert_eq!(elements(&request), *expected, "{command:?}");
        }
    }

    #[test]
    fn request_bodies_are_exact() {
        // Arrange
        let (full, bare) = (full_camera(), bare_camera());
        let cases = [
            (
                &full,
                absolute(0.5, 0.5),
                "AbsoluteMove",
                r#"<AbsoluteMove xmlns="http://www.onvif.org/ver20/ptz/wsdl"><ProfileToken>profile-1</ProfileToken><Position><PanTilt x="0.500" y="0.500" xmlns="http://www.onvif.org/ver10/schema" space="space:abs-pt"></PanTilt><Zoom x="1.000" xmlns="http://www.onvif.org/ver10/schema" space="space:abs-z"></Zoom></Position><Speed><PanTilt x="0.500" y="0.500" xmlns="http://www.onvif.org/ver10/schema" space="space:speed-pt"/><Zoom x="0.500" xmlns="http://www.onvif.org/ver10/schema" space="space:speed-z"/></Speed></AbsoluteMove>"#,
            ),
            (
                &full,
                relative(-0.5, 0.5),
                "RelativeMove",
                r#"<RelativeMove xmlns="http://www.onvif.org/ver20/ptz/wsdl"><ProfileToken>profile-1</ProfileToken><Translation><PanTilt x="-0.500" y="-0.500" xmlns="http://www.onvif.org/ver10/schema" space="space:rel-pt"></PanTilt><Zoom x="-0.500" xmlns="http://www.onvif.org/ver10/schema" space="space:rel-z"></Zoom></Translation><Speed><PanTilt x="0.500" y="0.500" xmlns="http://www.onvif.org/ver10/schema" space="space:speed-pt"/><Zoom x="0.500" xmlns="http://www.onvif.org/ver10/schema" space="space:speed-z"/></Speed></RelativeMove>"#,
            ),
            (
                &full,
                continuous(0.5, 0.5),
                "ContinuousMove",
                r#"<ContinuousMove xmlns="http://www.onvif.org/ver20/ptz/wsdl"><ProfileToken>profile-1</ProfileToken><Velocity><PanTilt x="0.250" y="0.250" xmlns="http://www.onvif.org/ver10/schema" space="space:cont-pt"></PanTilt><Zoom x="0.250" xmlns="http://www.onvif.org/ver10/schema" space="space:cont-z"></Zoom></Velocity></ContinuousMove>"#,
            ),
            (
                &bare,
                absolute(0.5, 0.5),
                "AbsoluteMove",
                r#"<AbsoluteMove xmlns="http://www.onvif.org/ver20/ptz/wsdl"><ProfileToken>profile-1</ProfileToken><Position><PanTilt x="0.500" y="0.500" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/PanTiltSpaces/PositionGenericSpace"></PanTilt><Zoom x="0.500" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/ZoomSpaces/PositionGenericSpace"></Zoom></Position><Speed><PanTilt x="0.500" y="0.500" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/PanTiltSpaces/GenericSpeedSpace"/><Zoom x="0.500" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/ZoomSpaces/ZoomGenericSpeedSpace"/></Speed></AbsoluteMove>"#,
            ),
            (
                &bare,
                relative(-0.5, 0.5),
                "RelativeMove",
                r#"<RelativeMove xmlns="http://www.onvif.org/ver20/ptz/wsdl"><ProfileToken>profile-1</ProfileToken><Translation><PanTilt x="-0.500" y="-0.500" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/PanTiltSpaces/TranslationGenericSpace"></PanTilt><Zoom x="0.000" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/ZoomSpaces/TranslationGenericSpace"></Zoom></Translation><Speed><PanTilt x="0.500" y="0.500" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/PanTiltSpaces/GenericSpeedSpace"/><Zoom x="0.500" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/ZoomSpaces/ZoomGenericSpeedSpace"/></Speed></RelativeMove>"#,
            ),
            (
                &bare,
                continuous(0.5, 0.5),
                "ContinuousMove",
                r#"<ContinuousMove xmlns="http://www.onvif.org/ver20/ptz/wsdl"><ProfileToken>profile-1</ProfileToken><Velocity><PanTilt x="0.250" y="0.250" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/PanTiltSpaces/VelocityGenericSpace"></PanTilt><Zoom x="0.250" xmlns="http://www.onvif.org/ver10/schema" space="http://www.onvif.org/ver10/tptz/ZoomSpaces/VelocityGenericSpace"></Zoom></Velocity></ContinuousMove>"#,
            ),
            (
                &full,
                Command::Stop,
                "Stop",
                r#"<Stop xmlns="http://www.onvif.org/ver20/ptz/wsdl"><ProfileToken>profile-1</ProfileToken><PanTilt>true</PanTilt><Zoom>true</Zoom></Stop>"#,
            ),
        ];

        for (range, command, operation, body) in cases {
            // Act
            let request = send(range, &mut PtzVector::default(), command);

            // Assert
            assert_eq!(request.namespace, "http://www.onvif.org/ver20/ptz/wsdl");
            assert_eq!(request.operation, operation);
            assert_eq!(request.body, body, "{command:?}");
        }
    }

    #[test]
    fn moves_are_clamped_to_both_ends_of_each_range() {
        // Arrange
        let range = full_camera();

        // Act / Assert
        assert_moves(
            &range,
            &[
                (
                    absolute(1000.0, 1000.0),
                    &[
                        "Position 10.000 5.000 space:abs-pt",
                        "Position 9.000 space:abs-z",
                        "Speed 0.800 0.800 space:speed-pt",
                        "Speed 0.800 space:speed-z",
                    ],
                ),
                (
                    absolute(-1000.0, -1000.0),
                    &[
                        "Position -10.000 -5.000 space:abs-pt",
                        "Position 1.000 space:abs-z",
                        "Speed 0.100 0.100 space:speed-pt",
                        "Speed 0.100 space:speed-z",
                    ],
                ),
                (
                    relative(1000.0, 1000.0),
                    &[
                        "Translation 4.000 3.000 space:rel-pt",
                        "Translation 2.000 space:rel-z",
                        "Speed 0.800 0.800 space:speed-pt",
                        "Speed 0.800 space:speed-z",
                    ],
                ),
                (
                    relative(-1000.0, -1000.0),
                    &[
                        "Translation -4.000 -3.000 space:rel-pt",
                        "Translation -2.000 space:rel-z",
                        "Speed 0.100 0.100 space:speed-pt",
                        "Speed 0.100 space:speed-z",
                    ],
                ),
                (
                    continuous(1000.0, 1000.0),
                    &[
                        "Velocity 0.600 0.400 space:cont-pt",
                        "Velocity 0.300 space:cont-z",
                    ],
                ),
                (
                    continuous(-1000.0, 1000.0),
                    &[
                        "Velocity -0.600 -0.400 space:cont-pt",
                        "Velocity -0.300 space:cont-z",
                    ],
                ),
                // The velocity is scaled by the clamped speed before it is clamped.
                (
                    continuous(1.0, -1000.0),
                    &[
                        "Velocity 0.100 0.100 space:cont-pt",
                        "Velocity 0.100 space:cont-z",
                    ],
                ),
            ],
        );
    }

    #[test]
    fn a_camera_without_option_spaces_uses_the_configuration_limits() {
        // Arrange: options without spaces, and an options body that is not XML
        let unreadable = ptz_config::update_range_from_options(
            ptz_config::extract_range_from_config(CONFIGURATIONS, "main"),
            "not xml",
        );

        for range in [camera(&[]), unreadable] {
            // Act / Assert
            assert_moves(
                &range,
                &[
                    (
                        absolute(1000.0, 1000.0),
                        &[
                            "Position 7.000 6.000 space:config-pt",
                            "Position 1.000 onvif:ZoomSpaces/PositionGenericSpace",
                            "Speed 1.000 1.000 onvif:PanTiltSpaces/GenericSpeedSpace",
                            "Speed 1.000 onvif:ZoomSpaces/ZoomGenericSpeedSpace",
                        ],
                    ),
                    (
                        relative(-1000.0, -1000.0),
                        &[
                            "Translation -7.000 -6.000 space:config-pt",
                            "Translation 0.000 onvif:ZoomSpaces/TranslationGenericSpace",
                            "Speed 0.000 0.000 onvif:PanTiltSpaces/GenericSpeedSpace",
                            "Speed 0.000 onvif:ZoomSpaces/ZoomGenericSpeedSpace",
                        ],
                    ),
                    (
                        continuous(-1000.0, 1.0),
                        &[
                            "Velocity -7.000 -6.000 space:config-pt",
                            "Velocity 0.000 onvif:ZoomSpaces/VelocityGenericSpace",
                        ],
                    ),
                ],
            );
        }
    }

    #[test]
    fn relative_and_continuous_moves_fall_back_to_the_absolute_spaces() {
        // Arrange
        let absolute_only = camera(&[absolute_pan_tilt(), absolute_zoom()]);
        let without_uris = camera(&[
            absolute_pan_tilt(),
            absolute_zoom(),
            relative_pan_tilt(""),
            relative_zoom(""),
            continuous_pan_tilt(""),
            continuous_zoom(""),
        ]);
        let own_pan_tilt = camera(&[
            absolute_pan_tilt(),
            absolute_zoom(),
            relative_pan_tilt("space:rel-pt"),
            continuous_pan_tilt("space:cont-pt"),
        ]);

        // Act / Assert: pan and tilt take the ranges and URIs of the absolute spaces; zoom, which those give positions for only, is left out
        assert_moves(
            &absolute_only,
            &[
                (
                    relative(-1000.0, 1000.0),
                    &[
                        "Translation -10.000 -5.000 space:abs-pt",
                        "Speed 1.000 1.000 onvif:PanTiltSpaces/GenericSpeedSpace",
                    ],
                ),
                (
                    continuous(1000.0, 1.0),
                    &["Velocity 10.000 5.000 space:abs-pt"],
                ),
            ],
        );
        // Assert: a space without a URI keeps its own range
        assert_moves(
            &without_uris,
            &[
                (
                    relative(1000.0, 1.0),
                    &[
                        "Translation 4.000 3.000 space:abs-pt",
                        "Translation 2.000 space:abs-z",
                        "Speed 1.000 1.000 onvif:PanTiltSpaces/GenericSpeedSpace",
                        "Speed 1.000 onvif:ZoomSpaces/ZoomGenericSpeedSpace",
                    ],
                ),
                (
                    continuous(1000.0, 1.0),
                    &[
                        "Velocity 0.600 0.400 space:abs-pt",
                        "Velocity 0.300 space:abs-z",
                    ],
                ),
            ],
        );
        // Assert: pan and tilt use their own spaces, and zoom is left out
        assert_moves(
            &own_pan_tilt,
            &[
                (
                    relative(1000.0, 1000.0),
                    &[
                        "Translation 4.000 3.000 space:rel-pt",
                        "Speed 1.000 1.000 onvif:PanTiltSpaces/GenericSpeedSpace",
                    ],
                ),
                (
                    continuous(1000.0, 1.0),
                    &["Velocity 0.600 0.400 space:cont-pt"],
                ),
            ],
        );
    }

    #[test]
    fn a_camera_without_zoom_spaces_is_sent_no_zoom() {
        // Arrange
        let range = camera(&[
            absolute_pan_tilt(),
            relative_pan_tilt("space:rel-pt"),
            continuous_pan_tilt("space:cont-pt"),
            pan_tilt_speed(),
        ]);

        // Act / Assert
        assert_moves(
            &range,
            &[
                (
                    absolute(1000.0, 1000.0),
                    &[
                        "Position 10.000 5.000 space:abs-pt",
                        "Speed 0.800 0.800 space:speed-pt",
                    ],
                ),
                (
                    relative(-1000.0, -1000.0),
                    &[
                        "Translation -4.000 -3.000 space:rel-pt",
                        "Speed 0.100 0.100 space:speed-pt",
                    ],
                ),
                (
                    continuous(1000.0, 1000.0),
                    &["Velocity 0.600 0.400 space:cont-pt"],
                ),
            ],
        );
    }

    /// A `main` configuration with these elements.
    fn configurations(elements: &str) -> String {
        format!(
            r#"<GetConfigurationsResponse><PTZConfiguration token="main">{elements}</PTZConfiguration></GetConfigurationsResponse>"#
        )
    }

    fn zoom_limits([min, max]: [&str; 2]) -> String {
        format!(
            "<ZoomLimits><Range><URI>space:limit-z</URI><XRange><Min>{min}</Min><Max>{max}</Max></XRange></Range></ZoomLimits>"
        )
    }

    /// Default spaces other than the generic ones, whose units the worker does not know.
    const DEFAULT_ABSOLUTE_ZOOM: &str = "<DefaultAbsoluteZoomPositionSpace>http://www.onvif.org/ver10/tptz/ZoomSpaces/PositionSpaceMillimeter</DefaultAbsoluteZoomPositionSpace>";
    const DEFAULT_RELATIVE_ZOOM: &str = "<DefaultRelativeZoomTranslationSpace>http://www.onvif.org/ver10/tptz/ZoomSpaces/TranslationSpaceMillimeter</DefaultRelativeZoomTranslationSpace>";
    const DEFAULT_CONTINUOUS_ZOOM: &str = "<DefaultContinuousZoomVelocitySpace>http://www.onvif.org/ver10/tptz/ZoomSpaces/VelocitySpaceMillimeter</DefaultContinuousZoomVelocitySpace>";

    #[test]
    fn a_zoom_space_the_configuration_names_counts_without_being_listed() {
        // Arrange: the listed spaces have no zoom
        let configured =
            |elements: &str| configured_camera(&configurations(elements), &[absolute_pan_tilt()]);
        let limits = zoom_limits(["2", "8"]);
        let every_move = configured(&format!(
            "{DEFAULT_ABSOLUTE_ZOOM}{DEFAULT_RELATIVE_ZOOM}{DEFAULT_CONTINUOUS_ZOOM}{limits}"
        ));
        let absolute_only = [
            configured(&limits),
            // ONVIF disables limits with -INF..INF (PTZ §5.2.1).
            configured(&zoom_limits(["-INF", "INF"])),
            configured(DEFAULT_ABSOLUTE_ZOOM),
        ];
        let speed = "Speed 1.000 1.000 onvif:PanTiltSpaces/GenericSpeedSpace";
        let zoom_speed = "Speed 1.000 onvif:ZoomSpaces/ZoomGenericSpeedSpace";
        let position = "Position 1.000 onvif:ZoomSpaces/PositionGenericSpace";

        // Act / Assert: each move type takes its generic space
        assert_moves(
            &every_move,
            &[
                (
                    absolute(1000.0, 1.0),
                    &[
                        "Position 10.000 5.000 space:abs-pt",
                        position,
                        speed,
                        zoom_speed,
                    ],
                ),
                (
                    relative(-1000.0, 1.0),
                    &[
                        "Translation -10.000 -5.000 space:abs-pt",
                        "Translation -1.000 onvif:ZoomSpaces/TranslationGenericSpace",
                        speed,
                        zoom_speed,
                    ],
                ),
                (
                    continuous(-1000.0, 1.0),
                    &[
                        "Velocity -10.000 -5.000 space:abs-pt",
                        "Velocity -1.000 onvif:ZoomSpaces/VelocityGenericSpace",
                    ],
                ),
            ],
        );
        // Assert: limits and a default position space name absolute zoom only
        for range in &absolute_only {
            assert_moves(
                range,
                &[
                    (
                        absolute(1000.0, 1.0),
                        &[
                            "Position 10.000 5.000 space:abs-pt",
                            position,
                            speed,
                            zoom_speed,
                        ],
                    ),
                    (
                        continuous(-1000.0, 1.0),
                        &["Velocity -10.000 -5.000 space:abs-pt"],
                    ),
                ],
            );
        }
    }

    #[test]
    fn a_listed_zoom_space_without_a_range_is_not_taken_as_absent() {
        // Arrange: only the limits name absolute zoom, whose range and URI the other moves borrow
        let configurations = configurations(&zoom_limits(["2", "8"]));
        let cameras = [
            "<URI>space:z</URI>",
            "<XRange><Min>-2</Min><Max>2</Max></XRange>",
        ]
        .map(|lacking| {
            let zoom = [
                "RelativeZoomTranslationSpace",
                "ContinuousZoomVelocitySpace",
            ]
            .map(|tag| format!("<{tag}>{lacking}</{tag}>"))
            .concat();
            configured_camera(&configurations, &[absolute_pan_tilt(), zoom])
        });
        let speed = "Speed 1.000 1.000 onvif:PanTiltSpaces/GenericSpeedSpace";
        let zoom_speed = "Speed 1.000 onvif:ZoomSpaces/ZoomGenericSpeedSpace";

        // Act / Assert: each move is sent in its own generic space
        for range in &cameras {
            assert_moves(
                range,
                &[
                    (
                        relative(0.5, 1.0),
                        &[
                            "Translation 0.500 0.500 space:abs-pt",
                            "Translation 0.500 onvif:ZoomSpaces/TranslationGenericSpace",
                            speed,
                            zoom_speed,
                        ],
                    ),
                    (
                        continuous(0.5, 1.0),
                        &[
                            "Velocity 0.500 0.500 space:abs-pt",
                            "Velocity 0.500 onvif:ZoomSpaces/VelocityGenericSpace",
                        ],
                    ),
                ],
            );
        }
    }

    #[test]
    fn an_empty_space_list_does_not_take_zoom_away() {
        // Arrange
        let configurations = configurations(
            "<DefaultAbsoluteZoomPositionSpace>http://www.onvif.org/ver10/tptz/ZoomSpaces/PositionGenericSpace</DefaultAbsoluteZoomPositionSpace>\
             <ZoomLimits><Range><URI>http://www.onvif.org/ver10/tptz/ZoomSpaces/PositionGenericSpace</URI><XRange><Min>0</Min><Max>1</Max></XRange></Range></ZoomLimits>",
        );
        let range = configured_camera(&configurations, &[]);

        // Act
        let request = send(&range, &mut PtzVector::default(), absolute(0.75, 0.5));

        // Assert
        assert_eq!(
            elements(&request)[1],
            "Position 0.750 onvif:ZoomSpaces/PositionGenericSpace"
        );
    }

    #[test]
    fn a_camera_with_only_a_zoom_speed_space_takes_its_speed_range() {
        // Arrange
        let range = camera(&[absolute_pan_tilt(), absolute_zoom(), zoom_speed()]);

        // Act / Assert
        assert_moves(
            &range,
            &[
                (
                    absolute(0.0, 1000.0),
                    &[
                        "Position 0.000 0.000 space:abs-pt",
                        "Position 1.000 space:abs-z",
                        "Speed 0.700 0.700 onvif:PanTiltSpaces/GenericSpeedSpace",
                        "Speed 0.700 space:speed-z",
                    ],
                ),
                (
                    absolute(0.0, -1000.0),
                    &[
                        "Position 0.000 0.000 space:abs-pt",
                        "Position 1.000 space:abs-z",
                        "Speed 0.300 0.300 onvif:PanTiltSpaces/GenericSpeedSpace",
                        "Speed 0.300 space:speed-z",
                    ],
                ),
            ],
        );
    }

    #[test]
    fn center_keeps_the_zoom_that_earlier_moves_reached() {
        // Arrange
        let range = full_camera();
        let mut position = absolute_position(PtzVector::default(), &range);
        let cases = [
            (relative(1000.0, 1.0), "Position 3.000 space:abs-z"),
            (absolute(5.0, 1.0), "Position 5.000 space:abs-z"),
            (relative(-1.5, 1.0), "Position 3.500 space:abs-z"),
            (relative(-1000.0, 1.0), "Position 1.500 space:abs-z"),
            (relative(-1000.0, 1.0), "Position 1.000 space:abs-z"),
        ];

        for (command, zoom) in cases {
            // Act
            send(&range, &mut position, command);
            let center = send(&range, &mut position, Command::Center { speed: 1000.0 });

            // Assert
            assert_eq!(center.operation, "AbsoluteMove");
            assert_eq!(
                elements(&center),
                [
                    "Position 0.000 0.000 space:abs-pt",
                    zoom,
                    "Speed 0.800 0.800 space:speed-pt",
                    "Speed 0.800 space:speed-z",
                ],
                "after {command:?}"
            );
        }
    }
}
