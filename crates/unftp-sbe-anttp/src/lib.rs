pub mod proto;

use crate::proto::archive::archive_service_client::ArchiveServiceClient;
use crate::proto::archive::{GetArchiveRequest, UpdateArchiveRequest, TruncateArchiveRequest, File};
use crate::proto::pnr::pnr_service_client::PnrServiceClient;
use crate::proto::pnr::{GetPnrRequest, PnrRecord, PnrRecordType, PnrZone, UpdatePnrRecordRequest};
use async_trait::async_trait;
use unftp_core::auth::UserDetail;
use unftp_core::storage::{Fileinfo, Metadata, Permissions, Result, StorageBackend, Error, ErrorKind};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use log::debug;
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock};
use tonic::transport::Channel;

pub mod ext;
pub use ext::ServerExt;

/// PNR record key holding the archive address: the zone's root (bare name) record.
pub const ARCHIVE_RECORD: &str = "";

/// The archive record of a PNR zone, as resolved from AntTP.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedArchive {
    pub address: String,
    pub ttl: u64,
    /// Mutable zones have a personal pointer and can be updated by their owner.
    pub is_mutable: bool,
}

impl ResolvedArchive {
    /// Extracts the archive record from a PNR zone. Only an `A` root record holds an address.
    pub fn from_zone(zone: &PnrZone) -> std::result::Result<Self, String> {
        let record = zone.records.get(ARCHIVE_RECORD)
            .ok_or_else(|| format!("PNR zone '{}' has no root record", zone.name))?;
        if record.record_type != PnrRecordType::A as i32 {
            return Err(format!("PNR zone '{}' root record is not an A record", zone.name));
        }
        let address = record.address.clone().filter(|address| !address.is_empty())
            .ok_or_else(|| format!("PNR zone '{}' root record has no address", zone.name))?;
        Ok(ResolvedArchive {
            address,
            ttl: record.ttl,
            is_mutable: zone.personal_address.is_some(),
        })
    }
}

/// Looks up the PNR zone `name` and returns its archive record.
pub async fn get_archive_record(pnr_client: &PnrServiceClient<Channel>, name: &str) -> std::result::Result<ResolvedArchive, String> {
    let mut client = pnr_client.clone();
    let response = client.get_pnr(tonic::Request::new(GetPnrRequest { name: name.to_string(), ..Default::default() })).await
        .map_err(|e| format!("Failed to resolve PNR name '{}': {}", name, e))?;
    let zone = response.into_inner().pnr_zone
        .ok_or_else(|| format!("PNR zone '{}' not found in response", name))?;
    ResolvedArchive::from_zone(&zone)
}

/// Points the archive (`A`) record of the PNR zone `name` at `address`, keeping its TTL.
pub async fn update_archive_record(pnr_client: &PnrServiceClient<Channel>, name: &str, address: String, ttl: u64, store_type: Option<String>) -> std::result::Result<(), String> {
    let mut client = pnr_client.clone();
    let request = tonic::Request::new(UpdatePnrRecordRequest {
        name: name.to_string(),
        record: ARCHIVE_RECORD.to_string(),
        pnr_record: Some(PnrRecord { address: Some(address), record_type: PnrRecordType::A as i32, ttl, text: None }),
        store_type,
        data_seed: None,
    });
    client.update_pnr_record(request).await
        .map(|_| ())
        .map_err(|e| format!("failed to update PNR '{}': {}", name, e))
}

#[derive(Debug, Clone)]
pub struct Anttp {
    client: ArchiveServiceClient<Channel>,
    pnr_client: PnrServiceClient<Channel>,
    address: Arc<RwLock<String>>,
    archive_name: Option<String>,
    /// Last archive record resolved from the PNR zone, if a name is configured.
    resolved: Arc<RwLock<Option<ResolvedArchive>>>,
    /// Serialises writes to the archive and its PNR record. Share it with anything else that
    /// updates the record (e.g. a network sync job), so one update cannot revert another.
    pnr_lock: Arc<Mutex<()>>,
    store_type: Option<String>,
}

impl Anttp {
    pub fn new(address: String) -> std::result::Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let endpoint = std::env::var("ANTTP_GRPC_ENDPOINT").unwrap_or_else(|_| "http://localhost:18887".to_string());
        let channel = tonic::transport::Channel::from_shared(endpoint)?.connect_lazy();
        let client = ArchiveServiceClient::new(channel.clone());
        let pnr_client = PnrServiceClient::new(channel);
        Ok(Self::with_clients(client, pnr_client, address, None, Arc::new(Mutex::new(()))))
    }

    /// `pnr_lock` is held while the archive and its PNR record are updated: pass the same lock
    /// to every instance (one is created per FTP session) and to any other writer of the record.
    pub fn new_with_pnr(address: String, pnr_client: PnrServiceClient<Channel>, archive_name: String, pnr_lock: Arc<Mutex<()>>) -> std::result::Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let endpoint = std::env::var("ANTTP_GRPC_ENDPOINT").unwrap_or_else(|_| "http://localhost:18887".to_string());
        let channel = tonic::transport::Channel::from_shared(endpoint)?.connect_lazy();
        let client = ArchiveServiceClient::new(channel);
        Ok(Self::with_clients(client, pnr_client, address, Some(archive_name), pnr_lock))
    }

    fn with_clients(client: ArchiveServiceClient<Channel>, pnr_client: PnrServiceClient<Channel>, address: String, archive_name: Option<String>, pnr_lock: Arc<Mutex<()>>) -> Self {
        Anttp {
            client,
            pnr_client,
            address: Arc::new(RwLock::new(address)),
            archive_name,
            resolved: Arc::new(RwLock::new(None)),
            pnr_lock,
            store_type: Some("disk".to_string()),
        }
    }

    /// Resolves the archive address from the PNR zone, if an archive name is configured.
    async fn resolve_pnr(&self) -> Result<()> {
        if let Some(ref archive_name) = self.archive_name {
            let resolved = get_archive_record(&self.pnr_client, archive_name).await
                .map_err(|e| Error::new(ErrorKind::PermanentFileNotAvailable, e))?;
            debug!("Resolved PNR name '{}' to archive [{}]", archive_name, resolved.address);
            *self.address.write().await = resolved.address.clone();
            *self.resolved.write().await = Some(resolved);
        }
        Ok(())
    }

    /// Takes the write lock and resolves the latest archive address, refusing writes to
    /// immutable PNR zones. Hold the returned guard until the PNR record has been updated.
    async fn resolve_pnr_for_write(&self) -> Result<OwnedMutexGuard<()>> {
        let guard = self.pnr_lock.clone().lock_owned().await;
        self.resolve_pnr().await?;
        if let (Some(archive_name), Some(resolved)) = (&self.archive_name, self.resolved.read().await.as_ref()) {
            if !resolved.is_mutable {
                return Err(Error::new(ErrorKind::PermissionDenied, format!("PNR zone '{}' is immutable", archive_name)));
            }
        }
        Ok(guard)
    }

    async fn update_pnr_with_store(&self, new_address: String, store_type: Option<String>) -> Result<()> {
        if let Some(ref archive_name) = self.archive_name {
            let mut resolved_guard = self.resolved.write().await;
            let ttl = resolved_guard.as_ref().map(|r| r.ttl).unwrap_or_default();
            update_archive_record(&self.pnr_client, archive_name, new_address.clone(), ttl, store_type).await
                .map_err(|e| Error::new(ErrorKind::PermanentFileNotAvailable, e))?;
            if let Some(resolved) = resolved_guard.as_mut() {
                resolved.address = new_address;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Meta {
    len: u64,
    is_dir: bool,
    modified: Option<SystemTime>,
}

const DIRECTORY_STR: &'static str = "DIRECTORY";

#[async_trait]
impl<User: UserDetail> StorageBackend<User> for Anttp {
    type Metadata = Meta;

    fn supported_features(&self) -> u32 {
        0
    }

    async fn metadata<P: AsRef<Path> + Send + Debug>(&self, _user: &User, path: P) -> Result<Self::Metadata> {
        debug!("FTP command: METADATA for path {:?}", path.as_ref());
        self.resolve_pnr().await?;
        let mut path_str = path.as_ref().to_string_lossy().into_owned();
        if path_str == "." {
            path_str = "".to_string();
        }
        let mut client = self.client.clone();
        let address = self.address.read().await.clone();
        let request = tonic::Request::new(GetArchiveRequest {
            address,
            path: Some(path_str),
            store_type: self.store_type.clone(),
        });

        let response = client.get_archive(request).await.map_err(|e| {
            if e.code() == tonic::Code::NotFound {
                Error::from(ErrorKind::PermanentFileNotAvailable)
            } else {
                Error::new(ErrorKind::PermanentFileNotAvailable, e)
            }
        })?;
        
        let inner = response.into_inner();
        
        Ok(Meta {
            len: inner.content.as_ref().map(|c| c.len() as u64).unwrap_or(0),
            is_dir: !inner.items.is_empty(),
            modified: None, // GetPublicArchiveResponse doesn't have a top-level modified date yet
        })
    }

    async fn list<P>(&self, _user: &User, path: P) -> Result<Vec<Fileinfo<PathBuf, Self::Metadata>>>
    where
        P: AsRef<Path> + Send + Debug,
    {
        debug!("FTP command: LIST for path {:?}", path.as_ref());
        self.resolve_pnr().await?;
        let path_str = path.as_ref().to_string_lossy().into_owned();
        let mut client = self.client.clone();
        let address = self.address.read().await.clone();
        let request = tonic::Request::new(GetArchiveRequest {
            address,
            path: Some(path_str),
            store_type: self.store_type.clone(),
        });

        let response = client.get_archive(request).await.map_err(|e| {
            if e.code() == tonic::Code::NotFound {
                Error::from(ErrorKind::PermanentFileNotAvailable)
            } else {
                Error::new(ErrorKind::PermanentFileNotAvailable, e)
            }
        })?;
        
        let inner = response.into_inner();
        let mut fis = Vec::new();
        for item in inner.items {
            let item_path = PathBuf::from(&item.name);
            fis.push(Fileinfo {
                path: item_path,
                metadata: Meta {
                    len: item.size,
                    is_dir: item.r#type.to_uppercase() == DIRECTORY_STR,
                    modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(item.modified)),
                },
            });
        }

        Ok(fis)
    }

    async fn get<P: AsRef<Path> + Send + Debug>(&self, _user: &User, path: P, _start_pos: u64) -> Result<Box<dyn tokio::io::AsyncRead + Send + Sync + Unpin>> {
        debug!("FTP command: GET for path {:?}", path.as_ref());
        self.resolve_pnr().await?;
        let path_str = path.as_ref().to_string_lossy().into_owned();
        let mut client = self.client.clone();
        let address = self.address.read().await.clone();
        let request = tonic::Request::new(GetArchiveRequest {
            address,
            path: Some(path_str),
            store_type: self.store_type.clone(),
        });

        let response = client.get_archive(request).await.map_err(|e| {
            if e.code() == tonic::Code::NotFound {
                Error::from(ErrorKind::PermanentFileNotAvailable)
            } else {
                Error::new(ErrorKind::PermanentFileNotAvailable, e)
            }
        })?;
        
        let inner = response.into_inner();
        let content = inner.content.ok_or_else(|| Error::from(ErrorKind::PermanentFileNotAvailable))?;
        
        Ok(Box::new(std::io::Cursor::new(content)) as Box<dyn tokio::io::AsyncRead + Send + Sync + Unpin>)
    }

    async fn put<P: AsRef<Path> + Send, R: tokio::io::AsyncRead + Send + Sync + 'static + Unpin>(
        &self,
        _user: &User,
        mut bytes: R,
        path: P,
        _start_pos: u64,
    ) -> Result<u64> {
        debug!("FTP command: PUT for path {:?}", path.as_ref());
        let mut content = Vec::new();
        bytes.read_to_end(&mut content).await
            .map_err(|e| Error::new(ErrorKind::LocalError, e))?;
        let len = content.len() as u64;
        let _write_guard = self.resolve_pnr_for_write().await?;

        let path_ref = path.as_ref();
        let path_str = path_ref.parent().unwrap_or(Path::new("")).to_str().unwrap_or_default().to_string();
        let filename = path_ref.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut client = self.client.clone();

        let mut address_guard = self.address.write().await;
        let request = tonic::Request::new(UpdateArchiveRequest {
            address: address_guard.clone(),
            files: vec![File {
                name: filename,
                content,
            }],
            path: Some(path_str),
            store_type: self.store_type.clone(),
        });

        let response = client.update_archive(request).await
            .map_err(|e| Error::new(ErrorKind::PermanentFileNotAvailable, e))?;

        if let Some(new_address) = response.into_inner().address {
            *address_guard = new_address.clone();
            drop(address_guard);
            // Update the PNR archive record to point to the new archive address if configured
            self.update_pnr_with_store(new_address, self.store_type.clone()).await?;
        } else {
            drop(address_guard);
        }

        Ok(len)
    }

    async fn del<P: AsRef<Path> + Send + Debug>(&self, _user: &User, path: P) -> Result<()> {
        debug!("FTP command: DEL for path {:?}", path.as_ref());
        let _write_guard = self.resolve_pnr_for_write().await?;
        let path_str = path.as_ref().to_string_lossy().into_owned();
        let mut client = self.client.clone();
        let mut address_guard = self.address.write().await;

        let request = tonic::Request::new(TruncateArchiveRequest {
            address: address_guard.clone(),
            path: path_str,
            store_type: self.store_type.clone(),
        });

        let response = client.truncate_archive(request).await
            .map_err(|e| Error::new(ErrorKind::PermanentFileNotAvailable, e))?;

        if let Some(new_address) = response.into_inner().address {
            *address_guard = new_address.clone();
            drop(address_guard);
            // Update the PNR archive record to point to the new archive address if configured
            self.update_pnr_with_store(new_address, self.store_type.clone()).await?;
        } else {
            drop(address_guard);
        }

        Ok(())
    }

    async fn rmd<P: AsRef<Path> + Send + Debug>(&self, _user: &User, path: P) -> Result<()> {
        self.del(_user, path).await
    }

    async fn mkd<P: AsRef<Path> + Send + Debug>(&self, _user: &User, path: P) -> Result<()> {
        debug!("FTP command: MKD for path {:?}", path.as_ref());
        let _write_guard = self.resolve_pnr_for_write().await?;
        let path_str = path.as_ref().to_string_lossy().into_owned();
        
        let mut client = self.client.clone();
        let mut address_guard = self.address.write().await;
        
        let request = tonic::Request::new(UpdateArchiveRequest {
            address: address_guard.clone(),
            files: vec![File {
                name: ".metadata".to_string(),
                content: "pad".as_bytes().to_vec(),
            }],
            path: Some(path_str),
            store_type: self.store_type.clone(),
        });

        let response = client.update_archive(request).await
            .map_err(|e| Error::new(ErrorKind::PermanentFileNotAvailable, e))?;
        
        if let Some(new_address) = response.into_inner().address {
            *address_guard = new_address.clone();
            drop(address_guard);
            // Update the PNR archive record to point to the new archive address if configured
            self.update_pnr_with_store(new_address, self.store_type.clone()).await?;
        } else {
            drop(address_guard);
        }

        Ok(())
    }

    async fn rename<P: AsRef<Path> + Send + Debug>(&self, _user: &User, _from: P, _to: P) -> Result<()> {
        Err(Error::from(ErrorKind::CommandNotImplemented))
    }

    async fn cwd<P: AsRef<Path> + Send + Debug>(&self, _user: &User, _path: P) -> Result<()> {
        Ok(())
    }
}

impl Metadata for Meta {
    fn len(&self) -> u64 {
        self.len
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }

    fn is_file(&self) -> bool {
        !self.is_dir
    }

    fn is_symlink(&self) -> bool {
        false
    }

    fn modified(&self) -> Result<SystemTime> {
        self.modified.ok_or_else(|| Error::from(ErrorKind::PermanentFileNotAvailable))
            .or_else(|_| Ok(SystemTime::now()))
    }

    fn gid(&self) -> u32 {
        0
    }

    fn uid(&self) -> u32 {
        0
    }

    fn links(&self) -> u64 {
        1
    }

    fn permissions(&self) -> Permissions {
        Permissions(0o7755)
    }

    fn readlink(&self) -> Option<&Path> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_anttp_new() {
        // Just verify it doesn't panic during construction if possible,
        // though it currently tries to connect immediately.
        // We use a dummy address.
        let addr = "efdcdc93db39d5ffef254f9bb3e069fc6315a1054f20a8b00343629f7773663b".to_string();
        let _ = Anttp::new(addr);
    }

    #[tokio::test]
    async fn test_meta_new() {
        let now = SystemTime::now();
        let meta = Meta {
            len: 100,
            is_dir: true,
            modified: Some(now),
        };
        assert_eq!(meta.len(), 100);
        assert!(meta.is_dir());
        assert!(!meta.is_file());
        assert_eq!(meta.modified().unwrap(), now);
    }

    #[tokio::test]
    async fn test_del_implemented() {
        let addr = "efdcdc93db39d5ffef254f9bb3e069fc6315a1054f20a8b00343629f7773663b".to_string();
        let anttp = Anttp::new(addr).unwrap();
        let user = unftp_core::auth::DefaultUser {};
        // This will try to connect to the real server (or fail if it's not running)
        // Since we don't have a mock server in unit tests, it's likely to return an error.
        // But the error should be from gRPC, not CommandNotImplemented.
        let result: Result<()> = anttp.del(&user, "some/path").await;
        match result {
            Err(e) => assert_ne!(e.kind(), ErrorKind::CommandNotImplemented),
            _ => {}
        }
    }

    #[tokio::test]
    async fn test_resolve_pnr_none() {
        let addr = "some_address".to_string();
        let anttp = Anttp::new(addr).unwrap();
        // Should succeed immediately as there is no archive name
        let result: Result<()> = anttp.resolve_pnr().await;
        result.unwrap();
        // Writes are allowed without an archive name
        anttp.resolve_pnr_for_write().await.unwrap();
        assert_eq!(*anttp.address.read().await, "some_address");
    }

    fn zone(records: Vec<(&str, &str, u64)>, personal_address: Option<&str>) -> PnrZone {
        PnrZone {
            name: "traktion".to_string(),
            records: records.into_iter()
                .map(|(key, address, ttl)| (key.to_string(), PnrRecord { address: Some(address.to_string()), record_type: PnrRecordType::A as i32, ttl, text: None }))
                .collect(),
            resolver_address: Some("resolver".to_string()),
            personal_address: personal_address.map(|s| s.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn test_resolved_archive_from_mutable_zone() {
        let resolved = ResolvedArchive::from_zone(&zone(vec![("", "archive1", 60), ("www", "other", 30)], Some("personal"))).unwrap();
        assert_eq!(resolved, ResolvedArchive { address: "archive1".to_string(), ttl: 60, is_mutable: true });
    }

    #[test]
    fn test_resolved_archive_from_immutable_zone() {
        let resolved = ResolvedArchive::from_zone(&zone(vec![("", "archive1", 99999)], None)).unwrap();
        assert!(!resolved.is_mutable);
        assert_eq!(resolved.ttl, 99999);
    }

    #[test]
    fn test_resolved_archive_rejects_non_a_root_record() {
        let mut txt_zone = zone(vec![], None);
        txt_zone.records.insert(ARCHIVE_RECORD.to_string(), PnrRecord { address: None, record_type: PnrRecordType::Txt as i32, ttl: 60, text: Some("hello".to_string()) });
        assert!(ResolvedArchive::from_zone(&txt_zone).unwrap_err().contains("not an A record"));
    }

    #[test]
    fn test_resolved_archive_missing_root_record() {
        assert!(ResolvedArchive::from_zone(&zone(vec![("www", "other", 30)], None)).is_err());
        assert!(ResolvedArchive::from_zone(&zone(vec![("", "", 30)], None)).is_err());
    }

    /// In-process PnrService holding a single zone, recording record updates.
    mod mock_pnr {
        use super::*;
        use crate::proto::pnr::pnr_service_server::{PnrService, PnrServiceServer};
        use crate::proto::pnr::{CreatePnrRequest, GetPnrRecordRequest, PnrRecordResponse, PnrResponse, UpdatePnrRequest};
        use tonic::{Request, Response, Status};

        pub struct MockPnr {
            pub zone: Arc<RwLock<PnrZone>>,
        }

        #[tonic::async_trait]
        impl PnrService for MockPnr {
            async fn create_pnr(&self, _: Request<CreatePnrRequest>) -> std::result::Result<Response<PnrResponse>, Status> {
                Err(Status::unimplemented("create_pnr"))
            }
            async fn update_pnr(&self, _: Request<UpdatePnrRequest>) -> std::result::Result<Response<PnrResponse>, Status> {
                Err(Status::unimplemented("update_pnr"))
            }
            async fn get_pnr_record(&self, _: Request<GetPnrRecordRequest>) -> std::result::Result<Response<PnrRecordResponse>, Status> {
                Err(Status::unimplemented("get_pnr_record"))
            }
            async fn update_pnr_record(&self, request: Request<UpdatePnrRecordRequest>) -> std::result::Result<Response<PnrResponse>, Status> {
                let req = request.into_inner();
                let mut zone = self.zone.write().await;
                if req.name != zone.name {
                    return Err(Status::not_found("unknown zone"));
                }
                if zone.personal_address.is_none() {
                    return Err(Status::invalid_argument("Cannot update an immutable PNR zone"));
                }
                zone.records.insert(req.record, req.pnr_record.unwrap());
                Ok(Response::new(PnrResponse { pnr_zone: Some(zone.clone()) }))
            }
            async fn get_pnr(&self, request: Request<GetPnrRequest>) -> std::result::Result<Response<PnrResponse>, Status> {
                let zone = self.zone.read().await;
                if request.into_inner().name != zone.name {
                    return Err(Status::not_found("unknown zone"));
                }
                Ok(Response::new(PnrResponse { pnr_zone: Some(zone.clone()) }))
            }
        }

        /// Starts the mock server and returns a client connected to it.
        pub async fn start(zone: PnrZone) -> (PnrServiceClient<Channel>, Arc<RwLock<PnrZone>>) {
            let zone = Arc::new(RwLock::new(zone));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let service = PnrServiceServer::new(MockPnr { zone: zone.clone() });
            tokio::spawn(tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)));
            let channel = Channel::from_shared(format!("http://{}", addr)).unwrap().connect().await.unwrap();
            (PnrServiceClient::new(channel), zone)
        }
    }

    #[tokio::test]
    async fn test_resolve_pnr_sets_archive_address() {
        let (pnr_client, _) = mock_pnr::start(zone(vec![("", "archive1", 60)], None)).await;
        let anttp = Anttp::new_with_pnr("initial".to_string(), pnr_client, "traktion".to_string(), Arc::new(Mutex::new(()))).unwrap();
        anttp.resolve_pnr().await.unwrap();
        assert_eq!(*anttp.address.read().await, "archive1");
    }

    #[tokio::test]
    async fn test_resolve_pnr_unknown_name() {
        let (pnr_client, _) = mock_pnr::start(zone(vec![("", "archive1", 60)], None)).await;
        let anttp = Anttp::new_with_pnr("initial".to_string(), pnr_client, "unknown".to_string(), Arc::new(Mutex::new(()))).unwrap();
        let err = anttp.resolve_pnr().await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermanentFileNotAvailable);
    }

    #[tokio::test]
    async fn test_write_to_immutable_pnr_is_denied() {
        let (pnr_client, _) = mock_pnr::start(zone(vec![("", "archive1", 60)], None)).await;
        let anttp = Anttp::new_with_pnr("initial".to_string(), pnr_client, "traktion".to_string(), Arc::new(Mutex::new(()))).unwrap();
        let err = anttp.resolve_pnr_for_write().await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn test_write_holds_shared_pnr_lock() {
        let (pnr_client, _) = mock_pnr::start(zone(vec![("", "archive1", 60)], Some("personal"))).await;
        let pnr_lock = Arc::new(Mutex::new(()));
        let anttp = Anttp::new_with_pnr("initial".to_string(), pnr_client, "traktion".to_string(), pnr_lock.clone()).unwrap();
        let guard = anttp.resolve_pnr_for_write().await.unwrap();
        assert!(pnr_lock.try_lock().is_err(), "other writers must wait while a write is in progress");
        drop(guard);
        assert!(pnr_lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn test_update_pnr_with_store_updates_root_record() {
        let (pnr_client, zone_state) = mock_pnr::start(zone(vec![("", "archive1", 120), ("www", "other", 30)], Some("personal"))).await;
        let anttp = Anttp::new_with_pnr("initial".to_string(), pnr_client, "traktion".to_string(), Arc::new(Mutex::new(()))).unwrap();
        anttp.resolve_pnr_for_write().await.unwrap();
        anttp.update_pnr_with_store("archive2".to_string(), Some("disk".to_string())).await.unwrap();

        let zone = zone_state.read().await;
        let root = zone.records.get(ARCHIVE_RECORD).unwrap();
        assert_eq!(root.address.as_deref(), Some("archive2"));
        assert_eq!(root.ttl, 120, "existing TTL is preserved");
        assert_eq!(zone.records.get("www").unwrap().address.as_deref(), Some("other"), "other records untouched");
        drop(zone);

        anttp.resolve_pnr().await.unwrap();
        assert_eq!(*anttp.address.read().await, "archive2");
    }
}
