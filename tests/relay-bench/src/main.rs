//! Loads a draft-18 MoQT relay over raw QUIC and prints what was delivered as
//! one JSON object. See README.md.

mod connect;
mod delivery;
mod histogram;
mod media;
mod run;
mod scenario;

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use anyhow::ensure;
use clap::Parser;
use serde::Serialize;

use crate::{
    delivery::{HEADER_LEN, MAX_OBJECT_BYTES},
    histogram::Summary,
    run::{Errors, Run},
    scenario::{Name, Scenario, Topology},
};

#[derive(Parser)]
// A capacity search sets `--subscribers` after the caller's arguments.
#[command(args_override_self = true)]
struct Args {
    /// The relay, as `moqt://host:port`.
    #[arg(long)]
    url: String,
    #[arg(long, required_unless_present = "probe")]
    scenario: Option<Name>,
    /// Only waits until the relay accepts a connection, up to 30 s.
    #[arg(long)]
    probe: bool,
    #[arg(long)]
    publishers: Option<usize>,
    #[arg(long)]
    subscribers: Option<usize>,
    #[arg(long, default_value_t = 3)]
    warmup_secs: u64,
    #[arg(long, default_value_t = 10)]
    measure_secs: u64,
    /// Connections opening at once.
    #[arg(long)]
    concurrency: Option<usize>,
    /// This and the next three: for a scenario with one track.
    #[arg(long)]
    objects_per_sec: Option<u32>,
    #[arg(long)]
    objects_per_group: Option<u32>,
    #[arg(long)]
    first_object_bytes: Option<usize>,
    #[arg(long)]
    object_bytes: Option<usize>,
}

impl Args {
    fn scenario(&self, name: Name) -> anyhow::Result<Scenario> {
        let mut scenario = name.scenario();
        match scenario.topology {
            Topology::Fanout => {
                scenario.publishers = self.publishers.unwrap_or(scenario.publishers);
                scenario.subscribers = self.subscribers.unwrap_or(scenario.subscribers);
            }
            Topology::Mesh => {
                let participants = self.publishers.or(self.subscribers);
                ensure!(
                    self.subscribers.is_none() || self.subscribers == participants,
                    "every participant of a meeting publishes and subscribes"
                );
                scenario.publishers = participants.unwrap_or(scenario.publishers);
                scenario.subscribers = scenario.publishers;
            }
            Topology::Connect => {}
        }
        scenario.concurrency = self.concurrency.unwrap_or(scenario.concurrency);
        ensure!(scenario.concurrency > 0, "--concurrency must not be 0");
        if scenario.topology != Topology::Connect {
            ensure!(scenario.publishers > 0, "--publishers must not be 0");
        }
        let overrides = self.objects_per_sec.is_some()
            || self.objects_per_group.is_some()
            || self.first_object_bytes.is_some()
            || self.object_bytes.is_some();
        ensure!(
            !overrides || scenario.tracks.len() == 1,
            "the track flags need a scenario with one track"
        );
        if let [track] = &mut scenario.tracks[..] {
            track.objects_per_sec = self.objects_per_sec.unwrap_or(track.objects_per_sec);
            track.objects_per_group = self.objects_per_group.unwrap_or(track.objects_per_group);
            track.first_object_bytes = self.first_object_bytes.unwrap_or(track.first_object_bytes);
            track.object_bytes = self.object_bytes.unwrap_or(track.object_bytes);
            ensure!(
                track.objects_per_sec > 0 && track.objects_per_group > 0,
                "a track needs objects"
            );
            let sizes = HEADER_LEN..=MAX_OBJECT_BYTES;
            ensure!(
                sizes.contains(&track.first_object_bytes) && sizes.contains(&track.object_bytes),
                "objects take {sizes:?} bytes"
            );
        }
        Ok(scenario)
    }
}

#[derive(Serialize)]
struct Report<'a> {
    scenario: &'a Scenario,
    warmup_secs: u64,
    measure_secs: u64,
    measured_secs: f64,
    objects: Objects,
    bytes_delivered: u64,
    errors: &'a Errors,
    subscriptions: u64,
    latency_us: Option<Summary>,
    /// Connect plus SETUP.
    setup_us: Option<Summary>,
    /// How late the publishers' ticks were; a late generator invalidates a run.
    publish_lag_us: Option<Summary>,
    connections: Option<u64>,
    connections_per_sec: Option<f64>,
}

#[derive(Default, Serialize)]
struct Objects {
    sent: u64,
    expected: u64,
    delivered: u64,
    missing: u64,
    duplicated: u64,
    corrupt: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "error".into()),
        )
        .init();
    let args = Args::parse();
    let Some(name) = args.scenario else {
        return connect::wait_until_accepting(&args.url).await;
    };
    let scenario = args.scenario(name)?;
    let run = Arc::new(Run::new(
        args.url.clone(),
        Duration::from_secs(args.warmup_secs),
        Duration::from_secs(args.measure_secs),
    ));

    let mut objects = Objects::default();
    let (mut subscriptions, mut connections) = (0, None);
    let mut media = None;
    let measured = if scenario.topology == Topology::Connect {
        let outcome = connect::run(run.clone(), &scenario).await?;
        connections = Some(outcome.connections);
        outcome.measured
    } else {
        let outcome = media::run(run.clone(), &scenario).await?;
        let delivered = run.delivered.load(Ordering::Relaxed);
        objects = Objects {
            sent: outcome.sent,
            expected: outcome.expected,
            delivered,
            missing: outcome.expected.saturating_sub(delivered),
            duplicated: run.duplicated.load(Ordering::Relaxed),
            corrupt: run.corrupt.load(Ordering::Relaxed),
        };
        subscriptions = outcome.subscriptions;
        media.insert(outcome).measured
    };

    let report = Report {
        scenario: &scenario,
        warmup_secs: args.warmup_secs,
        measure_secs: args.measure_secs,
        measured_secs: measured.as_secs_f64(),
        objects,
        bytes_delivered: run.bytes_delivered.load(Ordering::Relaxed),
        errors: &run.errors,
        subscriptions,
        latency_us: run.latency_us.summary(),
        setup_us: run.setup_us.summary(),
        publish_lag_us: run.publish_lag_us.summary(),
        connections,
        connections_per_sec: connections.map(|count| count as f64 / measured.as_secs_f64()),
    };
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}
