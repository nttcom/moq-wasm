use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::net::TcpListener;

use crate::{
    ServeArgs, api_server::ApiServer, recordings::Recordings, search_index::SearchIndex,
    search_retention::SearchRetentionTask, store::RecordingStore,
};

pub(crate) async fn serve(mut args: ServeArgs) -> Result<()> {
    let store = RecordingStore::open(&args.store)?;
    let search = SearchIndex::from_args(&args.search)?.map(Arc::new);
    let listen = args.listen;
    let allowed_origins = std::mem::take(&mut args.allowed_origins);
    let retention = search
        .as_ref()
        .map(|search| SearchRetentionTask::run(Arc::clone(search), args.search_retention_days));
    let recordings = Arc::new(Recordings::new(args, store));
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("cannot listen on {listen}"))?;
    let server = ApiServer::run(listener, recordings, allowed_origins, search);
    tracing::info!(listen_address = %listen, "recording API listening");
    http_server::shutdown_signal().await?;
    tracing::info!("shutting down");
    drop(server);
    drop(retention);
    Ok(())
}
