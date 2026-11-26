use std::{
    ffi::{CStr, c_void},
    ptr, slice,
    sync::{Arc, atomic::Ordering},
};

use anyhow::{Context, Result};
use broadcast::{Broadcast, BroadcastWriter, PushOutcome, SourceTracks};
use mediapack::MediaEvent;

use super::{Publish, Shared, contain_panic, output, output_info, register_output};
use crate::{
    libobs::{
        EncoderPacket, OBS_ENCODER_VIDEO, OBS_OUTPUT_AV, OBS_OUTPUT_DISCONNECTED,
        OBS_OUTPUT_ENCODED, OBS_OUTPUT_SERVICE, ObsData, ObsEncoder, ObsOutput, ObsOutputInfo,
        obs_encoder_get_extra_data, obs_output_can_begin_data_capture,
        obs_output_get_audio_encoder, obs_output_get_service, obs_output_get_video_encoder,
        obs_output_initialize_encoders, obs_service_get_settings,
    },
    media_input::{MediaInput, ticks_to_micros},
};

/// The output protocol name that ties `moqt_service` to `moqt_output`.
pub(crate) const PROTOCOL: &CStr = c"MoQT";

/// `moqt_output`: the packets of OBS's H.264 and AAC encoders, started by
/// **Start Streaming** with `moqt_service` as the destination.
pub(super) fn register() {
    register_output(&ObsOutputInfo {
        flags: OBS_OUTPUT_AV | OBS_OUTPUT_ENCODED | OBS_OUTPUT_SERVICE,
        encoded_packet: Some(encoded_packet),
        encoded_video_codecs: c"h264".as_ptr(),
        encoded_audio_codecs: c"aac".as_ptr(),
        protocols: PROTOCOL.as_ptr(),
        ..output_info::<Encoded>(c"moqt_output")
    });
}

struct Encoded {
    writer: BroadcastWriter,
    media: MediaInput,
}

impl Publish for Encoded {
    const NAME: &'static CStr = c"MoQT Output";

    unsafe fn settings(output: *mut ObsOutput) -> *mut ObsData {
        // SAFETY: the caller's contract; the frontend gives the output its
        // service before starting it.
        unsafe { obs_service_get_settings(obs_output_get_service(output)) }
    }

    unsafe fn prepare(output: *mut ObsOutput) -> bool {
        // SAFETY: the caller's contract.
        unsafe {
            obs_output_can_begin_data_capture(output, 0)
                && obs_output_initialize_encoders(output, 0)
        }
    }

    fn open(broadcast: Broadcast, _output: &Arc<Shared<Self>>) -> Result<Self> {
        Ok(Self {
            writer: BroadcastWriter::run(broadcast, SourceTracks::default()),
            media: MediaInput::default(),
        })
    }

    fn broadcast(&self) -> &Broadcast {
        self.writer.broadcast()
    }
}

impl Shared<Encoded> {
    fn encoded_packet(&self, packet: &EncoderPacket) {
        self.deliver(OBS_OUTPUT_DISCONNECTED, |state| self.push(state, packet));
    }

    fn push(&self, state: &mut Encoded, packet: &EncoderPacket) -> Result<()> {
        let is_video = packet.encoder_type == OBS_ENCODER_VIDEO;
        let micros = |ticks| {
            ticks_to_micros(ticks, packet.timebase_num, packet.timebase_den)
                .context("the encoder packet has no usable timebase")
        };
        // SAFETY: libobs keeps the packet data and the encoders' extra data
        // alive for the duration of the `encoded_packet` callback.
        let events = unsafe {
            let payload = slice::from_raw_parts(packet.data, packet.size);
            if is_video {
                let extra_data = extra_data(obs_output_get_video_encoder(self.output.0));
                state.media.video(
                    extra_data,
                    payload,
                    micros(packet.pts)?,
                    micros(packet.dts)?,
                )?
            } else {
                let extra_data = extra_data(obs_output_get_audio_encoder(self.output.0, 0));
                state
                    .media
                    .audio(extra_data, payload, micros(packet.pts)?)?
            }
        };
        for event in events {
            let is_video_sample = matches!(event, MediaEvent::Video(_));
            if state.writer.push(event)? == PushOutcome::Dropped && is_video_sample {
                self.dropped_frames.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.total_bytes
            .fetch_add(packet.size as u64, Ordering::Relaxed);
        Ok(())
    }
}

/// # Safety
/// `encoder` is null or a live libobs encoder, and the returned slice is not
/// used after the encoder is reconfigured or released.
unsafe fn extra_data<'a>(encoder: *const ObsEncoder) -> &'a [u8] {
    let mut data = ptr::null_mut();
    let mut size = 0;
    // SAFETY: the caller's contract; libobs fills both out-parameters on success.
    unsafe {
        if encoder.is_null()
            || !obs_encoder_get_extra_data(encoder, &mut data, &mut size)
            || data.is_null()
        {
            return &[];
        }
        slice::from_raw_parts(data, size)
    }
}

unsafe extern "C" fn encoded_packet(data: *mut c_void, packet: *mut EncoderPacket) {
    let output = unsafe { output::<Encoded>(data) };
    let packet = unsafe { &*packet };
    contain_panic((), || output.shared.encoded_packet(packet));
}
