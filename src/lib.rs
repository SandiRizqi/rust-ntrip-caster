//! Small NTRIP caster for company RTK base stations, with a status page.

pub mod caster;
pub mod config;
pub mod geo;
pub mod ntrip;
pub mod rtcm;
pub mod state;
pub mod sync;
pub mod web;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

pub struct Running {
    pub hub: Arc<state::Hub>,
    pub ntrip_addr: SocketAddr,
    pub web_addr: SocketAddr,
}

/// Binds both listeners and starts all background tasks on the current runtime.
pub async fn start(config: config::Config) -> std::io::Result<Running> {
    std::fs::create_dir_all(&config.server.data_dir)?;
    let ntrip = TcpListener::bind(&config.server.ntrip_listen).await?;
    let web = TcpListener::bind(&config.server.web_listen).await?;
    let (ntrip_addr, web_addr) = (ntrip.local_addr()?, web.local_addr()?);
    let hub = state::Hub::new(config);
    sync::load_cache(&hub);
    tokio::spawn(caster::serve(hub.clone(), ntrip));
    tokio::spawn(web::serve(hub.clone(), web));
    tokio::spawn(sync::run(hub.clone()));
    let ticker = hub.clone();
    tokio::spawn(async move {
        let mut n: u64 = 0;
        let mut every = tokio::time::interval(Duration::from_secs(1));
        loop {
            every.tick().await;
            n += 1;
            ticker.tick(n.is_multiple_of(60));
        }
    });
    Ok(Running { hub, ntrip_addr, web_addr })
}
