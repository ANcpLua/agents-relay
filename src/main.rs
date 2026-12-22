use std::{env, error::Error, path::PathBuf, time::Duration};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::watch,
    time::sleep,
};

const USAGE: &str =
    "usage: agents-relay [drop-pending <claude.ai|gemini-web|unknown> | drop-rules | sign-ins]";

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let db_path = env::var("RELAY_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/data/relay.sqlite"));
    // RUNBOOK section 4 runs these with `fly ssh console` as the relay's user; no argument starts
    // the relay.
    let args: Vec<String> = env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => {}
        ["drop-pending", via] => {
            let dropped = agents_relay::drop_pending_mail(&db_path, via)?;
            println!(
                "dropped {dropped} item(s) that {via} queued for the Mac, and the rows that confirm its earlier mail"
            );
            return Ok(());
        }
        ["drop-rules"] => {
            let dropped = agents_relay::drop_rules(&db_path)?;
            println!(
                "dropped {dropped} stored rules file(s); mac_rules has none until Vitals sends them again"
            );
            return Ok(());
        }
        ["sign-ins"] => {
            for line in agents_relay::sign_in_report(&db_path)? {
                println!("{line}");
            }
            return Ok(());
        }
        _ => return Err(USAGE.into()),
    }
    let origin = env::var("PUBLIC_URL").unwrap_or_else(|_| "https://agents.otel.cc".into());
    let bind = env::var("BIND_ADDRESS").unwrap_or_else(|_| "0.0.0.0".into());
    let port: u16 = env::var("PORT").unwrap_or_else(|_| "8080".into()).parse()?;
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
    // Fly sends SIGINT (`ctrl_c` below) before it stops or replaces the machine; other hosts send
    // SIGTERM. Closing the link then makes Vitals reconnect to the next process.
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
