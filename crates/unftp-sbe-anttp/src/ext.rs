use crate::Anttp;
use libunftp::{Server, ServerBuilder};

use crate::proto::pnr::pnr_service_client::PnrServiceClient;
use std::sync::Arc;
use tokio::sync::Mutex;
use tonic::transport::Channel;
use unftp_core::auth::DefaultUser;

/// Extension trait purely for construction convenience.
pub trait ServerExt {
    /// Create a new `Server` with the given AntTP address.
    ///
    /// # Example
    ///
    /// ```rust
    /// use libunftp::Server;
    /// use unftp_sbe_anttp::ServerExt;
    ///
    /// let server = Server::with_anttp("some_address");
    /// ```
    fn with_anttp(address: impl Into<String>) -> ServerBuilder<Anttp, DefaultUser> {
        let address = address.into();
        libunftp::ServerBuilder::new(Box::new(move || {
            let address = address.clone();
            Anttp::new(address).expect("Cannot connect to AntTP")
        }))
    }

    /// Create a new `Server` whose archive address is resolved from the PNR name `archive_name`.
    ///
    /// `pnr_lock` is held by FTP sessions while they update the archive and its PNR record.
    /// Hold it in any other code that updates the record, so the updates cannot revert each other.
    fn with_anttp_pnr(address: impl Into<String>, pnr_client: PnrServiceClient<Channel>, archive_name: String, pnr_lock: Arc<Mutex<()>>) -> ServerBuilder<Anttp, DefaultUser> {
        let address = address.into();
        libunftp::ServerBuilder::new(Box::new(move || {
            let address = address.clone();
            Anttp::new_with_pnr(address, pnr_client.clone(), archive_name.clone(), pnr_lock.clone()).expect("Cannot connect to AntTP")
        }))
    }
}

impl ServerExt for Server<Anttp, DefaultUser> {}
