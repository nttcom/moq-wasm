mod credential;
mod ingest_publisher;
mod namespace;
mod renditions;
mod rtmp;
mod rtp;
mod srt;
mod stats_panel;

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::Result;
use app_registry::{Location, LocationVariables, RegistryReader, RegistryStore};
use clap::ArgGroup;
use tokio::sync::Semaphore;

pub(crate) use self::credential::StreamKeys;
use self::{
    ingest_publisher::IngestOptions,
    stats_panel::{ConnectionRegistry, StatsPanel},
};
use crate::RelayArgs;

/// A stream the relay refused tries the relay again only after the hold, so it
/// costs one relay session per hold instead of one per attempt (a libsrt retry
/// every few tens of milliseconds, or every RTP datagram). A fix that keeps
/// the stream's credential, such as a namespace granted in the registry, waits
/// at most as long as a stream key change waits for the registry cache.
const REFUSAL_HOLD: Duration = Duration::from_secs(5);

#[cfg(test)]
fn test_options(relay: Option<crate::relay_target::RelayTarget>) -> IngestOptions {
    IngestOptions {
        relay,
        transcode: false,
        stats: None,
        stream_keys: StreamKeys::default(),
    }
}

fn wall_clock() -> mediapack::Timestamp {
    mediapack::Timestamp::from_micros(moqt::executor::system_time().as_micros() as u64)
}

#[derive(clap::Args, Debug)]
#[command(group(
    ArgGroup::new("input")
        .args(["rtmp_addr", "rtmps_addr", "srt_addr", "rtp_sdp"])
        .required(true)
        .multiple(true)
))]
pub(crate) struct Args {
    #[command(flatten)]
    pub(crate) relay: RelayArgs,

    /// RTMP listen address (e.g. 0.0.0.0:1935); plaintext RTMP input is off without it
    #[arg(long)]
    rtmp_addr: Option<String>,

    /// RTMPS (RTMP over TLS) listen address (e.g. 0.0.0.0:443); RTMPS input is off without it
    #[arg(long, requires_all = ["tls_cert", "tls_key"])]
    rtmps_addr: Option<String>,

    /// PEM certificate chain RTMPS serves
    #[arg(long, requires = "rtmps_addr")]
    tls_cert: Option<PathBuf>,

    /// PEM private key of --tls-cert
    #[arg(long, requires = "rtmps_addr")]
    tls_key: Option<PathBuf>,

    /// SRT listen address (e.g. 0.0.0.0:9000); SRT input is off without it
    #[arg(long)]
    srt_addr: Option<String>,

    /// SDP file describing the RTP session to receive; RTP input is off without it
    #[arg(long)]
    rtp_sdp: Option<PathBuf>,

    /// MoQT namespace the RTP session is published under
    #[arg(long, default_value = "anon/rtp/live")]
    rtp_namespace: String,

    /// Connections served at once, counted apart for RTMP (with RTMPS) and for SRT
    #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u32).range(1..))]
    max_connections: u32,

    /// Re-encode video into the standard renditions below the source resolution
    #[arg(long)]
    transcode: bool,

    /// Redraw the QUIC statistics of every relay connection on stdout once a second; logs move to stderr
    #[arg(long)]
    pub(crate) stats: bool,
}

pub(crate) async fn run(args: Args) -> Result<()> {
    let stats = args.stats.then(|| {
        let registry = ConnectionRegistry::default();
        (StatsPanel::run(registry.clone()), registry)
    });

    let options = IngestOptions {
        relay: args.relay.relay_target(),
        transcode: args.transcode,
        stats: stats.as_ref().map(|(_, registry)| registry.clone()),
        stream_keys: stream_keys()?,
    };
    let rtp_namespace = rtp::parse_namespace(&args.rtp_namespace)?;
    let rtmps = match (args.rtmps_addr, args.tls_cert, args.tls_key) {
        (Some(addr), Some(cert), Some(key)) => Some((addr, rtmp::tls_acceptor(&cert, &key)?)),
        _ => None,
    };
    let (rtmp_options, rtmps_options, srt_options) =
        (options.clone(), options.clone(), options.clone());
    let rtmp_connections = Arc::new(Semaphore::new(args.max_connections as usize));
    let rtmps_connections = rtmp_connections.clone();
    let srt_connections = Arc::new(Semaphore::new(args.max_connections as usize));
    tokio::try_join!(
        async {
            match args.rtmp_addr {
                Some(addr) => {
                    rtmp::run_rtmp_listener(addr, None, rtmp_options, rtmp_connections).await
                }
                None => Ok(()),
            }
        },
        async {
            match rtmps {
                Some((addr, acceptor)) => {
                    let tls = Some(acceptor);
                    rtmp::run_rtmp_listener(addr, tls, rtmps_options, rtmps_connections).await
                }
                None => Ok(()),
            }
        },
        async {
            match args.srt_addr {
                Some(addr) => srt::run_srt_listener(addr, srt_options, srt_connections).await,
                None => Ok(()),
            }
        },
        async {
            match args.rtp_sdp {
                Some(sdp_path) => rtp::run_rtp_listener(sdp_path, rtp_namespace, options).await,
                None => Ok(()),
            }
        },
    )?;

    Ok(())
}

fn stream_keys() -> Result<StreamKeys> {
    let location = Location::from_env(&LocationVariables {
        file: "INGEST_GATEWAY_REGISTRY_FILE",
        bucket: "INGEST_GATEWAY_REGISTRY_BUCKET",
        object: "INGEST_GATEWAY_REGISTRY_OBJECT",
    })?;
    match location {
        Some(location) => {
            tracing::info!("stream keys are checked against the app registry");
            let registry = RegistryReader::new(RegistryStore::new(location)?);
            Ok(StreamKeys::new(registry))
        }
        None => Ok(StreamKeys::default()),
    }
}
