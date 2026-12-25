use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use google_cloud::ObjectTokens;
use tokio::{net::TcpListener, sync::OwnedRwLockWriteGuard};

use crate::{
    ServeArgs, api_auth,
    api_server::ApiServer,
    bot_recordings::BotRecordings,
    follow_ups::FollowUps,
    recordings::Recordings,
    search_index::SearchIndex,
    search_retention::SearchRetentionTask,
    store::{RecordingStore, gcs_bucket},
};

pub(crate) async fn serve(args: ServeArgs) -> Result<()> {
    let store = RecordingStore::open(&args.store)?;
    let search = SearchIndex::from_args(&args.search)?.map(Arc::new);
    let listen = args.listen;
    let retention = search
        .as_ref()
        .map(|search| SearchRetentionTask::run(Arc::clone(search), args.search_retention_days));
    let listener = bind(listen).await?;
    let mut bot = None;
    if let Some(address) = args.bot_listen {
        let follow_ups = FollowUps::from_args(&args, store.clone())?;
        // Other stores are written by the bot directly.
        let tokens = gcs_bucket(&args.store)
            .map(|bucket| ObjectTokens::new(reqwest::Client::new(), bucket.to_string()));
        bot = Some((bind(address).await?, follow_ups, tokens));
        tracing::info!(listen_address = %address, "recording bot API listening");
    }
    let api = RecorderApi::run(args, store, search, listener, bot);
    tracing::info!(listen_address = %listen, "recording API listening");
    http_server::shutdown_signal().await?;
    tracing::info!("shutting down");
    // Held to the end, so that no later finish starts jobs a shutdown could cut.
    let _drained = api.stop().await;
    drop(retention);
    Ok(())
}

async fn bind(address: SocketAddr) -> Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot listen on {address}"))
}

/// The recording API and, on its own listener, the routes `recorder bot` calls.
/// They serve until dropped.
pub(crate) struct RecorderApi {
    public: ApiServer,
    pub(crate) bot: Option<(ApiServer, Arc<BotRecordings>)>,
}

impl RecorderApi {
    pub(crate) fn run(
        mut args: ServeArgs,
        store: RecordingStore,
        search: Option<Arc<SearchIndex>>,
        listener: TcpListener,
        bot: Option<(TcpListener, FollowUps, Option<ObjectTokens>)>,
    ) -> Self {
        let bot = bot.map(|(listener, follow_ups, tokens)| {
            let vts = api_auth::vts_client(&args);
            let bots = BotRecordings::new(store.clone(), vts, follow_ups, search.clone(), tokens);
            let bots = Arc::new(bots);
            (ApiServer::run_bot(listener, Arc::clone(&bots)), bots)
        });
        let allowed_origins = std::mem::take(&mut args.allowed_origins);
        let recordings = Arc::new(Recordings::new(args, store));
        Self {
            public: ApiServer::run(listener, recordings, allowed_origins, search),
            bot,
        }
    }

    /// Drains the requests in progress, then waits for the finishes under way to
    /// start their jobs.
    pub(crate) async fn stop(self) -> Option<OwnedRwLockWriteGuard<()>> {
        let Some((server, bots)) = self.bot else {
            self.public.drain().await;
            return None;
        };
        tokio::join!(self.public.drain(), server.drain());
        Some(bots.drain().await)
    }
}
