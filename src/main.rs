use std::{env, error::Error, path::PathBuf, time::Duration};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::watch,
    time::sleep,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let origin = env::var("PUBLIC_URL").unwrap_or_else(|_| "https://agents.otel.cc".into());
    let bind = env::var("BIND_ADDRESS").unwrap_or_else(|_| "0.0.0.0".into());
    let port: u16 = env::var("PORT").unwrap_or_else(|_| "8080".into()).parse()?;
    let db_path = env::var("RELAY_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/data/relay.sqlite"));
    let require_key = matches!(
        env::var("RELAY_REQUIRE_KEY").as_deref(),
        Ok("1" | "true" | "TRUE" | "yes")
    );
    let (stop, stopping) = watch::channel(false);
    let app = agents_relay::app_with_options(
        &origin,
        &env::var("OWNER_PASSPHRASE").map_err(|_| "missing OWNER_PASSPHRASE")?,
        &env::var("LINK_TOKEN").map_err(|_| "missing LINK_TOKEN")?,
        &env::var("SIGNING_KEY").map_err(|_| "missing SIGNING_KEY")?,
        stopping,
        agents_relay::RelayOptions {
            db_path: Some(db_path.as_path()),
            require_key,
        },
    )?;
    // The relay runs as PID 1, which ignores SIGTERM without a handler. Railway sends it
    // when a newer deployment takes over; closing the link then moves Vitals to that one.
    let mut terminate = signal(SignalKind::terminate())?;
    let listener = TcpListener::bind((bind.as_str(), port)).await?;
    eprintln!(
        "agents-relay listening on {} (db={}, require_key={})",
        listener.local_addr()?,
        db_path.display(),
        require_key
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            eprintln!("agents-relay stopping: closing the Mac link so Vitals reconnects");
            let _ = stop.send(true);
            // Give each link a moment to send its close frame before connections drain.
            sleep(Duration::from_secs(1)).await;
        })
        .await?;
    Ok(())
}
