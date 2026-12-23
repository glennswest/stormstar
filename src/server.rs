//! The server: every router over one database, on plain HTTP, TLS or both.

use std::sync::Arc;

use axum::Router;
use tokio::net::TcpListener;

use crate::api::{self, channels::ChannelState, mirrors::MirrorState};
use crate::auth::{self, Tokens};
use crate::config::Config;
use crate::content::{apt_channel::AptChannels, channel::Channels, download, mirror::Mirrors, serve};
use crate::tls::TlsListener;
use crate::{db, web};

/// The whole application, without the mirrors' own work.
pub fn app(config: Config) -> anyhow::Result<Router> {
    Ok(open(config)?.0)
}

/// Open the data directory and build the whole application, with the mirrors
/// that `serve` keeps current.
pub fn open(config: Config) -> anyhow::Result<(Router, Arc<Mirrors>)> {
    config.ensure_dirs()?;
    let database = Arc::new(db::open_db(&format!("{}/db/stormstar.db", config.data_dir))?);
    let channels = Arc::new(Channels::open(database.clone(), &config)?);
    let apt = Arc::new(AptChannels::open(&config)?);
    let mirrors = Arc::new(Mirrors::open(&config)?);
    let tokens = Arc::new(Tokens::new(&config.tokens)?);
    let config = Arc::new(config);
    let progress = download::new_progress_map();

    let app = api::router(api::AppState {
        db: database.clone(),
        config: config.clone(),
        progress: progress.clone(),
    })
    .merge(serve::routes().with_state(serve::ContentState {
        db: database.clone(),
        config: config.clone(),
        progress: progress.clone(),
    }))
    .merge(web::routes().with_state(web::WebState { db: database, config: config.clone(), progress }))
    // What a pod's probes ask.
    .route("/healthz", axum::routing::get(api::health))
    .route("/health", axum::routing::get(api::health))
    .merge(api::mirrors::routes().with_state(MirrorState { mirrors: mirrors.clone(), config: config.clone() }))
    .merge(api::channels::routes().with_state(ChannelState { channels: channels.clone(), apt, tokens, config }));
    Ok((app.layer(axum::middleware::from_fn_with_state(channels, auth::guard_channels)), mirrors))
}

/// Serve until `shutdown` resolves.
pub async fn serve(config: Config, shutdown: impl std::future::Future<Output = ()> + Send + 'static) -> anyhow::Result<()> {
    let listen = config.listen.clone();
    let tls = config.tls.clone();
    // Making the first RSA key takes seconds.
    let (app, mirrors) = tokio::task::spawn_blocking(move || open(config)).await??;
    let mirroring = tokio::spawn(mirrors.run());

    let (stop, stopped) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = stop.send(true);
    });
    let stopping = || {
        let mut stopped = stopped.clone();
        async move {
            let _ = stopped.wait_for(|stop| *stop).await;
        }
    };

    let (plain, secure) = match &tls {
        None => (Some(listen), None),
        Some(t) => match &t.listen {
            None => (None, Some((listen, t))),
            Some(address) => (Some(listen), Some((address.clone(), t))),
        },
    };
    let plain = async {
        if let Some(address) = plain {
            let listener = TcpListener::bind(&address).await?;
            tracing::info!("Listening on http://{address}");
            axum::serve(listener, app.clone()).with_graceful_shutdown(stopping()).await?;
        }
        anyhow::Ok(())
    };
    let secure = async {
        if let Some((address, tls)) = secure {
            let listener = TlsListener::new(TcpListener::bind(&address).await?, tls)?;
            tracing::info!("Listening on https://{address}");
            axum::serve(listener, app.clone()).with_graceful_shutdown(stopping()).await?;
        }
        anyhow::Ok(())
    };
    let served = tokio::try_join!(plain, secure);
    mirroring.abort();
    served?;
    Ok(())
}
