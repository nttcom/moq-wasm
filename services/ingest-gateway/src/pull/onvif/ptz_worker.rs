use crate::pull::onvif::app_config::Target;
use crate::pull::onvif::onvif_client::OnvifClient;
use crate::pull::onvif::onvif_requests::{self, OnvifRequest, PtzVector};
use crate::pull::onvif::ptz_config::{AxisRange, PtzRange};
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
    match command {
        Command::Absolute {
            pan,
            tilt,
            zoom,
            speed,
        } => {
            *position = absolute_position(PtzVector { pan, tilt, zoom }, range);
            let speed = speed_range.clamp(speed);
            onvif_requests::absolute_move(profile, *position, speed, range.absolute_spaces())
        }
        Command::Relative {
            pan,
            tilt,
            zoom,
            speed,
        } => {
            let translation = clamp(
                PtzVector { pan, tilt, zoom },
                range.relative_pan_tilt_range(),
                range.relative_zoom_range(),
            );
            let moved = PtzVector {
                pan: position.pan + translation.pan,
                tilt: position.tilt + translation.tilt,
                zoom: position.zoom + translation.zoom,
            };
            *position = absolute_position(moved, range);
            let speed = speed_range.clamp(speed);
            onvif_requests::relative_move(profile, translation, speed, range.relative_spaces())
        }
        Command::Continuous {
            pan,
            tilt,
            zoom,
            speed,
        } => {
            let speed = speed_range.clamp(speed);
            let velocity = clamp(
                PtzVector {
                    pan: pan * speed,
                    tilt: tilt * speed,
                    zoom: zoom * speed,
                },
                range.continuous_pan_tilt_range(),
                range.continuous_zoom_range(),
            );
            onvif_requests::continuous_move(profile, velocity, range.continuous_spaces())
        }
        Command::Stop => onvif_requests::stop(profile),
        Command::Center { speed } => {
            let centered = PtzVector {
                zoom: position.zoom,
                ..PtzVector::default()
            };
            *position = absolute_position(centered, range);
            let speed = speed_range.clamp(speed);
            onvif_requests::absolute_move(profile, *position, speed, range.absolute_spaces())
        }
    }
}

fn absolute_position(vector: PtzVector, range: &PtzRange) -> PtzVector {
    clamp(
        vector,
        range.absolute_pan_tilt_range(),
        range.absolute_zoom_range(),
    )
}

fn clamp(vector: PtzVector, (pan, tilt): (AxisRange, AxisRange), zoom: AxisRange) -> PtzVector {
    PtzVector {
        pan: pan.clamp(vector.pan),
        tilt: tilt.clamp(vector.tilt),
        zoom: zoom.clamp(vector.zoom),
    }
}
