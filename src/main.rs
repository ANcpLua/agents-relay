use std::{env, error::Error};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let origin = env::var("PUBLIC_URL").unwrap_or_else(|_| "https://agents.otel.cc".into());
    let bind = env::var("BIND_ADDRESS").unwrap_or_else(|_| "0.0.0.0".into());
    let port: u16 = env::var("PORT").unwrap_or_else(|_| "8080".into()).parse()?;
    let app = agents_relay::app(
        &origin,
        &env::var("OWNER_PASSPHRASE").map_err(|_| "missing OWNER_PASSPHRASE")?,
        &env::var("LINK_TOKEN").map_err(|_| "missing LINK_TOKEN")?,
        &env::var("SIGNING_KEY").map_err(|_| "missing SIGNING_KEY")?,
    )?;
    let listener = TcpListener::bind((bind.as_str(), port)).await?;
    eprintln!("agents-relay listening on {}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}
