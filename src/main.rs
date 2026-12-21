use clap::Parser;
use tonic::transport::Channel;
use unftp_sbe_anttp::proto::pnr::pnr_service_client::PnrServiceClient;
use unftp_sbe_anttp::proto::archive::archive_service_client::ArchiveServiceClient;
use unftp_sbe_anttp::proto::archive::PushArchiveRequest;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{self, Duration};
use log::{info, error, warn};
use unftp_sbe_anttp::{ServerExt, get_archive_record, update_archive_record};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// The AntTP archive hash to use
    #[arg(short, long, default_value = "efdcdc93db39d5ffef254f9bb3e069fc6315a1054f20a8b00343629f7773663b")]
    archive: String,

    /// Optional PNR name to resolve the archive address from AntTP (uses the zone's root record)
    #[arg(short = 'p', long = "pnr-name", alias = "pointer-name")]
    pnr_name: Option<String>,

    /// The listen address for the FTP server (e.g., 127.0.0.1:2121)
    #[arg(short = 'l', long = "listen-address", default_value = "127.0.0.1:2121")]
    listen_address: String,

    /// Network sync interval in minutes (only used when a PNR name is provided)
    #[arg(short = 'n', long = "network-sync-timer", default_value = "10")]
    network_sync_timer: u64,
}

#[tokio::main]
pub async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();

    // Use the PNR-aware server builder when a PNR name was specified; otherwise the default
    let server = if let Some(ref pnr_name) = args.pnr_name {
        let endpoint = std::env::var("ANTTP_GRPC_ENDPOINT").unwrap_or_else(|_| "http://localhost:18887".to_string());
        let channel = Channel::from_shared(endpoint.clone()).expect("Invalid endpoint").connect_lazy();
        let pnr_client = PnrServiceClient::new(channel.clone());
        // Shared by FTP sessions and the sync job, so their PNR record updates cannot revert each other
        let pnr_lock = Arc::new(Mutex::new(()));

        // Start background network sync job (only when PNR name provided)
        start_network_sync_job(pnr_name.clone(), args.network_sync_timer, endpoint, pnr_lock.clone());

        libunftp::Server::with_anttp_pnr(&args.archive, pnr_client, pnr_name.clone(), pnr_lock)
    } else {
        libunftp::Server::with_anttp(&args.archive)
    }
    .greeting("Welcome to ANT FTP server")
    .passive_ports(50000..=65535)
    .build()
    .unwrap();

    server.listen(&args.listen_address).await.expect("Failed to start FTP listener");
}

fn start_network_sync_job(pnr_name: String, sync_minutes: u64, endpoint: String, pnr_lock: Arc<Mutex<()>>) {
    tokio::spawn(async move {
        let channel_bg = Channel::from_shared(endpoint).expect("Invalid endpoint").connect_lazy();
        let pnr_client_bg = PnrServiceClient::new(channel_bg.clone());
        let mut archive_client_bg = ArchiveServiceClient::new(channel_bg);
        let last_synced: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let mut interval = time::interval(Duration::from_secs(sync_minutes * 60));
        loop {
            interval.tick().await;
            // Read current archive address from the PNR zone
            let resolved = match get_archive_record(&pnr_client_bg, &pnr_name).await {
                Ok(resolved) => resolved,
                Err(e) => {
                    error!("Network sync: {}", e);
                    continue;
                }
            };
            let current_addr = resolved.address;
            let mut last = last_synced.lock().await;
            if last.as_ref() == Some(&current_addr) {
                continue;
            }
            info!("Network sync: Change detected. Pushing archive {} to network", current_addr);
            // Push archive to network
            let push_req = tonic::Request::new(PushArchiveRequest { address: current_addr.clone(), store_type: Some("network".to_string()) });
            if let Err(e) = archive_client_bg.push_archive(push_req).await {
                error!("Network sync: failed to push archive: {}", e);
                continue;
            }
            // Pushing can take a while, so it runs without the lock. Take it now, so no FTP write
            // can move the record on between checking it and updating it. If one already did,
            // writing current_addr would revert it, so leave it for the next tick to sync.
            let _write_guard = pnr_lock.lock().await;
            match get_archive_record(&pnr_client_bg, &pnr_name).await {
                Ok(latest) if latest.address == current_addr => {}
                Ok(latest) => {
                    // Sync the newer archive straight away, rather than waiting a whole interval
                    // (with steady writes, every push could otherwise be overtaken).
                    info!("Network sync: PNR {} changed to {} during push; syncing it now", pnr_name, latest.address);
                    interval.reset_immediately();
                    continue;
                }
                Err(e) => {
                    error!("Network sync: {}", e);
                    continue;
                }
            }
            // Update PNR record on network (immutable zones cannot be changed)
            if resolved.is_mutable {
                if let Err(e) = update_archive_record(&pnr_client_bg, &pnr_name, current_addr.clone(), resolved.ttl, Some("network".to_string())).await {
                    error!("Network sync: {}", e);
                    continue;
                }
                info!("Network sync: Successfully synced archive and PNR {} to network", pnr_name);
            } else {
                warn!("Network sync: PNR {} is immutable; pushed archive only", pnr_name);
            }
            *last = Some(current_addr);
        }
    });
}
