//! Start the kernel over the log in `<dir>`, say how long it took, idle for
//! `<secs>`, then stop: what `measure.sh` times and samples. Ready is when
//! the start returns; `first_call` adds one authenticated `me`.
//!
//! `kernel-consumer <dir> <secs> [embedded|listen]`. `listen` (the HTTP
//! server on loopback) needs the `http` feature.

#[cfg(feature = "http")]
use senate_server as runtime;
#[cfg(not(feature = "http"))]
use sins::engine as runtime;

use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "http")]
use kernel_consumer::config;
use kernel_consumer::{ALICE, Directory, start};
use runtime::Credentials;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let began = Instant::now();
    let mut args = std::env::args().skip(1);
    let usage = "usage: kernel-consumer <dir> <secs> [embedded|listen]";
    let dir = std::path::PathBuf::from(args.next().ok_or(usage)?);
    let secs: u64 = args.next().ok_or(usage)?.parse()?;
    let mode = args.next().unwrap_or_else(|| "embedded".into());
    let auth = Arc::new(Directory::default());
    let idle = Duration::from_secs(secs);
    match mode.as_str() {
        "embedded" => {
            let senate = start(&dir, auth).await?;
            let ready = began.elapsed();
            senate.client().me(&Credentials::bearer(ALICE)).await?;
            println!(
                "ready {} first_call {}",
                ready.as_micros(),
                began.elapsed().as_micros()
            );
            tokio::time::sleep(idle).await;
            senate.shutdown().await?;
        }
        #[cfg(feature = "http")]
        "listen" => {
            let config = config(&dir);
            let store = sins::storage::connect(&config.database_url).await?;
            let running = runtime::Server::builder(config, store)
                .auth(auth)
                .start()
                .await?;
            println!(
                "ready {} listening {}",
                began.elapsed().as_micros(),
                running.local_addr
            );
            tokio::time::sleep(idle).await;
            running.shutdown().await?;
        }
        other => return Err(format!("no mode {other:?} in this build; {usage}").into()),
    }
    Ok(())
}
