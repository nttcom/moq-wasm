//! `recorder` without a subcommand: records one broadcast.

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use moqt::Session;
use object_store::ObjectStore;
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
};
use url::Url;

use crate::{
    Args,
    archive::{self, ArchiveSource},
    archive_chunks::ChunkWriter,
    archive_receiver::{CatalogFeed, CurrentGroup},
    recorder::{
        BroadcastOptions, Content, RefusedCatalog, UploadTarget, default_output_path, list_tracks,
        record_broadcast,
    },
    relay::{RelayConnection, ServiceToken},
    token_renewal::{TokenRenewal, read_token_file},
    upload_task::UploadTask,
};

pub(crate) async fn run(args: Args) -> Result<()> {
    let auth_token = match &args.auth_token_file {
        Some(path) => Some(read_token_file(path).await?),
        None => args.auth_token.clone(),
    };
    let connection = RelayConnection::connect_service(
        &args.relay,
        !args.insecure_skip_tls_verify,
        &ServiceToken {
            token: auth_token,
            renewal: args.auth_token_file.clone().map(TokenRenewal::File),
        },
    )
    .await?;
    let session = &connection.session;
    let result = if args.list_tracks {
        list_tracks(session, &args.namespace).await
    } else if args.archive {
        archive_until_interrupted(session, &args).await
    } else {
        record_until_interrupted(session, &args).await
    };
    connection.close().await;
    result
}

async fn record_until_interrupted(session: &Session, args: &Args) -> Result<()> {
    let upload_task = args
        .upload
        .as_ref()
        .map(|url| {
            let (store, prefix) = upload_location(url)?;
            anyhow::Ok((UploadTask::run(store.into(), None), prefix))
        })
        .transpose()?;
    let options = BroadcastOptions {
        content: Content::Camera,
        video_track: args.video_track.clone(),
        max_video_height: args.max_video_height,
        audio_track: args.audio_track.clone(),
        layout: args.layout,
        from_cache: args.from_cache,
        segment_length: args.segment_seconds.map(Duration::from_secs),
        upload: upload_task.as_ref().map(|(task, prefix)| UploadTarget {
            queue: task.queue(),
            prefix: prefix.clone(),
        }),
        refused_catalog: RefusedCatalog::Fail,
    };
    let path = args
        .output
        .clone()
        .unwrap_or_else(|| default_output_path(&args.namespace, SystemTime::now()));
    let catalog = CatalogFeed::subscribe(session, &args.namespace, CurrentGroup::Optional).await?;
    // One listener for the whole recording: tokio drops a SIGINT that arrives
    // while no listener is registered, such as between two `select!` polls.
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (stop_sender, stop) = watch::channel(false);
    let mut files = Vec::new();
    let result = {
        let recording = record_broadcast(
            session,
            &args.namespace,
            path,
            &options,
            &catalog,
            stop,
            &mut files,
        );
        tokio::pin!(recording);
        tokio::select! {
            result = &mut recording => result,
            _ = interrupt.recv() => {
                tracing::info!("stopping on Ctrl-C");
                let _ = stop_sender.send(true);
                recording.await
            }
        }
    };
    if let Some((task, _)) = upload_task {
        tracing::info!("waiting for the uploads to finish");
        task.finish().await;
    }
    result
}

fn upload_location(url: &Url) -> Result<(Box<dyn ObjectStore>, object_store::path::Path)> {
    object_store::parse_url_opts(url, std::env::vars())
        .with_context(|| format!("cannot use {url} as the upload location"))
}

async fn archive_until_interrupted(session: &Session, args: &Args) -> Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let path = args.output.clone().unwrap_or_else(|| {
        default_output_path(&args.namespace, SystemTime::now()).with_extension("jsonl")
    });
    let chunks = args
        .upload
        .as_ref()
        .map(|url| {
            let (store, mut prefix) = upload_location(url)?;
            prefix.extend(args.namespace.split('/'));
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .context("archive output must have a UTF-8 file name")?;
            Ok::<_, anyhow::Error>(ChunkWriter::new(
                Arc::from(store),
                prefix.join(name),
                args.namespace.clone(),
            ))
        })
        .transpose()?;
    let options = BroadcastOptions {
        content: Content::Camera,
        video_track: args.video_track.clone(),
        max_video_height: args.max_video_height,
        audio_track: args.audio_track.clone(),
        layout: args.layout,
        from_cache: false,
        segment_length: None,
        upload: None,
        refused_catalog: RefusedCatalog::Fail,
    };
    let catalog = CatalogFeed::subscribe(session, &args.namespace, CurrentGroup::Required).await?;
    let source = ArchiveSource {
        session,
        namespace: &args.namespace,
        catalog: &catalog,
    };
    let stop = async {
        let _ = interrupt.recv().await;
    };
    archive::record_broadcast(
        &source,
        Some(path),
        &options,
        chunks,
        None,
        stop,
        &mut Vec::new(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interrupt_raised_while_not_awaited_is_received_later() {
        // Arrange
        let mut interrupt = signal(SignalKind::interrupt()).unwrap();

        // Act: the runtime handles the SIGINT during the sleep, as it does while `Recording::push_video` awaits
        let status = std::process::Command::new("kill")
            .args(["-INT", &std::process::id().to_string()])
            .status()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let received = tokio::time::timeout(Duration::from_secs(2), interrupt.recv()).await;

        // Assert
        assert!(status.success());
        assert!(received.is_ok(), "the SIGINT was lost");
    }
}
