use super::*;
use anyhow::{Context, bail};
use psess_protocol::{
    FILE_UPLOAD_CHUNK_BYTES, FILE_UPLOAD_MAX_BYTES, PEER_FILE_WINDOW_BYTES,
    binary_frames::{
        FileBeginMetadata, FileEncoding, FileTransferFrame, decode_file_transfer_frame,
        encode_file_transfer_frame,
    },
};
use tokio::{fs::File, io::AsyncReadExt, sync::OwnedSemaphorePermit};

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MIME: &str = "application/octet-stream";

enum Packet {
    Progress(u64),
    Receipt(Value),
    Begin(u64),
    Chunk(Bytes, OwnedSemaphorePermit),
    End,
}

struct Pending {
    id: String,
    tx: mpsc::Sender<Result<Packet>>,
}

impl Pending {
    fn deliver(&self, route: &Route, packet: Result<Packet>) {
        // A slow disk must not stall the shared link or displace unrelated events.
        if self.tx.try_send(packet).is_err() {
            route.stop("resource_limit", "Host file transfer buffer limit reached");
        }
    }

    fn decode(&self, route: &Route, bytes: Bytes) -> Result<Packet> {
        let frame = decode_file_transfer_frame(&bytes)?;
        ensure!(
            frame.request_id() == self.id,
            "Wrong file transfer request ID"
        );
        match frame {
            FileTransferFrame::Begin { metadata, .. } => {
                ensure!(
                    metadata.size <= FILE_UPLOAD_MAX_BYTES,
                    "Peer file is too large"
                );
                Ok(Packet::Begin(metadata.size))
            }
            FileTransferFrame::Chunk { payload, .. } => {
                ensure!(
                    (1..=FILE_UPLOAD_CHUNK_BYTES).contains(&payload.len()),
                    "Invalid peer file chunk size"
                );
                let permit = route
                    .budget
                    .clone()
                    .try_acquire_many_owned(bytes.len().try_into()?)
                    .map_err(|_| {
                        HostError::new("resource_limit", "Connected host buffer limit reached")
                    })?;
                Ok(Packet::Chunk(bytes.slice_ref(payload), permit))
            }
            FileTransferFrame::End { .. } => Ok(Packet::End),
        }
    }
}

#[derive(Default)]
pub(super) struct Inbox(Mutex<Option<Pending>>);

impl Inbox {
    pub(super) fn binary(&self, route: &Route, bytes: Bytes) {
        let slot = self.0.lock().unwrap();
        let Some(pending) = slot.as_ref() else {
            route.stop("invalid_message", "Unexpected host binary frame");
            return;
        };
        pending.deliver(route, pending.decode(route, bytes));
    }

    pub(super) fn reply(&self, route: &Route, message: &mut Value) -> bool {
        let Some(
            kind @ ("file.upload.update"
            | "file.upload.response"
            | "file_explorer_response"
            | "rpc_error"),
        ) = message["type"].as_str()
        else {
            return false;
        };
        let slot = self.0.lock().unwrap();
        let Some(pending) = slot.as_ref() else {
            return kind == "file.upload.update";
        };
        let payload = &message["payload"];
        let packet = if payload["requestId"] != pending.id {
            if kind == "rpc_error" {
                return false;
            }
            Err(anyhow!("Wrong file transfer request ID"))
        } else if kind == "rpc_error" {
            Err(remote_error(message).into())
        } else if let Some(error) = payload["error"].as_str() {
            Err(anyhow!("{error}"))
        } else if kind == "file.upload.update" {
            payload["receivedBytes"]
                .as_u64()
                .map(Packet::Progress)
                .context("Invalid file upload progress")
        } else if kind == "file.upload.response"
            && payload.get("error").is_some_and(Value::is_null)
            && payload.get("file").is_some_and(Value::is_null)
        {
            Ok(Packet::Receipt(message["payload"]["peerFile"].take()))
        } else {
            Err(anyhow!("Invalid peer file response"))
        };
        pending.deliver(route, packet);
        true
    }
}

struct Transfer<'a> {
    client: &'a HostClient,
    rx: mpsc::Receiver<Result<Packet>>,
    complete: bool,
}

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        self.client.transfers.0.lock().unwrap().take();
        if !self.complete {
            // Closing this one-shot channel also releases the peer's staged operation.
            self.client
                .route
                .stop("host_offline", "Host file transfer interrupted");
        }
    }
}

impl Transfer<'_> {
    async fn next(&mut self) -> Result<Packet> {
        self.client
            .route
            .file_step(async { self.rx.recv().await.context("Host file transfer closed")? })
            .await
    }
}

impl Route {
    async fn file_step<T, E: Into<anyhow::Error>>(
        &self,
        step: impl Future<Output = Result<T, E>>,
    ) -> Result<T> {
        tokio::select! { biased;
            _ = self.cancel.cancelled() => {
                let failure = self.failure.lock().unwrap();
                match failure.as_ref() {
                    Some((code, message)) => Err(HostError::new(code, message).into()),
                    None => Err(anyhow!("Host file transfer cancelled")),
                }
            }
            result = tokio::time::timeout(IDLE_TIMEOUT, step) => {
                result.context("Host file transfer timed out")?.map_err(Into::into)
            }
        }
    }

    async fn send_file_frame(&self, frame: FileTransferFrame<'_>) -> Result<()> {
        let bytes = encode_file_transfer_frame(&frame)?;
        self.send(HostFrame::Binary(bytes.into())).await
    }
}

fn advance(packet: Packet, confirmed: &mut u64, sent: u64) -> Result<()> {
    let Packet::Progress(received) = packet else {
        bail!("Unexpected response before file upload completed");
    };
    ensure!(
        received == *confirmed + PEER_FILE_WINDOW_BYTES && received <= sent,
        "Invalid file upload progress"
    );
    *confirmed = received;
    Ok(())
}

impl HostClient {
    async fn start_transfer(&self, id: &str, message: Value) -> Result<Transfer<'_>> {
        let (tx, rx) = mpsc::channel(256);
        {
            let mut slot = self.transfers.0.lock().unwrap();
            ensure!(slot.is_none(), "Host file transfer already active");
            *slot = Some(Pending { id: id.into(), tx });
        }
        let transfer = Transfer {
            client: self,
            rx,
            complete: false,
        };
        let text = serde_json::to_string(&json!({"type":"session","message":message}))?;
        self.route.send(HostFrame::Text(text)).await?;
        Ok(transfer)
    }

    pub(crate) async fn upload_peer_file(
        &self,
        cwd: &str,
        remote_path: &str,
        overwrite: bool,
        source: File,
        size: u64,
    ) -> Result<()> {
        let metadata = self.route.file_step(source.metadata()).await?;
        ensure!(
            metadata.len() == size,
            "Upload source changed before transfer"
        );
        let file = source.into_std().await;
        let revision = crate::files::revision(&file, &metadata)?;
        let mut source = File::from_std(file);
        let id = uuid::Uuid::new_v4().to_string();
        let name = remote_path.rsplit(['/', '\\']).next().unwrap();
        let message = json!({
            "type":"file.upload.request", "requestId":id, "fileName":name, "size":size,
            "mimeType":MIME, "modifiedAt":"",
            "peerTarget":{"cwd":cwd,"path":remote_path,"overwrite":overwrite}
        });
        let mut transfer = self.start_transfer(&id, message).await?;
        // Binary frames can overtake the routed text request. Admission binds the ID first.
        ensure!(
            matches!(transfer.next().await?, Packet::Progress(0)),
            "Expected file upload admission"
        );
        self.route
            .send_file_frame(FileTransferFrame::Begin {
                request_id: &id,
                metadata: FileBeginMetadata {
                    mime: MIME.into(),
                    size,
                    encoding: FileEncoding::Binary,
                    modified_at: String::new(),
                    revision: None,
                    file_name: Some(name.into()),
                },
            })
            .await?;
        let header = encode_file_transfer_frame(&FileTransferFrame::Chunk {
            request_id: &id,
            payload: &[],
        })?;
        let mut sent = 0;
        let mut confirmed = 0;
        while sent < size {
            // Two windows of full chunks fit both routes' nonblocking input queues.
            if sent - confirmed == 2 * PEER_FILE_WINDOW_BYTES {
                advance(transfer.next().await?, &mut confirmed, sent)?;
            }
            let n = (size - sent).min(FILE_UPLOAD_CHUNK_BYTES as u64) as usize;
            let mut bytes = Vec::with_capacity(header.len() + n);
            bytes.extend_from_slice(&header);
            bytes.resize(header.len() + n, 0);
            self.route
                .file_step(async {
                    source
                        .read_exact(&mut bytes[header.len()..])
                        .await
                        .context("Upload source changed or could not be read")
                })
                .await?;
            while let Ok(packet) = transfer.rx.try_recv() {
                advance(packet?, &mut confirmed, sent)?;
            }
            self.route.send(HostFrame::Binary(bytes.into())).await?;
            sent += n as u64;
        }
        let eof = self.route.file_step(source.read(&mut [0])).await? == 0;
        let metadata = self.route.file_step(source.metadata()).await?;
        let file = source.into_std().await;
        ensure!(
            eof && crate::files::revision(&file, &metadata)? == revision,
            "Upload source changed during transfer"
        );
        while let Ok(packet) = transfer.rx.try_recv() {
            advance(packet?, &mut confirmed, sent)?;
        }
        self.route
            .send_file_frame(FileTransferFrame::End { request_id: &id })
            .await?;
        loop {
            match transfer.next().await? {
                Packet::Receipt(receipt) => {
                    ensure!(
                        receipt["size"].as_u64() == Some(size) && receipt["path"] == remote_path,
                        "Peer file upload receipt does not match the requested file"
                    );
                    transfer.complete = true;
                    return Ok(());
                }
                packet => advance(packet, &mut confirmed, sent)?,
            }
        }
    }

    pub(crate) async fn download_peer_file(
        &self,
        cwd: &str,
        remote_path: &str,
        destination: &mut File,
    ) -> Result<u64> {
        let id = uuid::Uuid::new_v4().to_string();
        let message = json!({
            "type":"file_explorer_request", "requestId":id, "cwd":cwd, "path":remote_path,
            "mode":"file", "acceptBinary":true, "maxBytes":FILE_UPLOAD_MAX_BYTES, "peerTransfer":true
        });
        let mut transfer = self.start_transfer(&id, message).await?;
        let Packet::Begin(size) = transfer.next().await? else {
            bail!("Expected file download metadata");
        };
        let mut remaining = size;
        loop {
            match transfer.next().await? {
                Packet::Chunk(bytes, _permit) => {
                    remaining = remaining
                        .checked_sub(bytes.len() as u64)
                        .context("File download exceeds declared size")?;
                    self.route.file_step(destination.write_all(&bytes)).await?;
                }
                Packet::End => {
                    ensure!(remaining == 0, "File download ended before declared size");
                    self.route.file_step(destination.flush()).await?;
                    transfer.complete = true;
                    return Ok(size);
                }
                _ => bail!("Unexpected file download frame"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> (HostClient, mpsc::Receiver<InputFrame>) {
        let (input, rx) = mpsc::channel(256);
        let route = Arc::new(Route {
            registration: "peer".into(),
            source: "mcp".into(),
            scope: "test".into(),
            input,
            cancel: CancellationToken::new(),
            budget: Arc::new(Semaphore::new(16 * 1024 * 1024)),
            failure: Mutex::new(None),
            owner: None,
        });
        let client = HostClient {
            route,
            pending: Default::default(),
            transfers: Default::default(),
            events: AsyncMutex::new(mpsc::channel(1).1),
            info: Value::Null,
        };
        (client, rx)
    }

    async fn request_id(rx: &mut mpsc::Receiver<InputFrame>) -> String {
        let HostFrame::Text(text) = rx.recv().await.unwrap().frame else {
            panic!("Expected a file request");
        };
        let envelope: Value = serde_json::from_str(&text).unwrap();
        envelope["message"]["requestId"].as_str().unwrap().into()
    }

    #[tokio::test]
    async fn permission_failure_precedes_any_binary_upload() {
        let (client, mut rx) = client();
        let source = File::from_std(tempfile::tempfile().unwrap());
        let upload = client.upload_peer_file("/peer", "out", false, source, 0);
        let peer = async {
            let id = request_id(&mut rx).await;
            client.transfers.reply(
                &client.route,
                &mut json!({
                    "type":"rpc_error",
                    "payload":{"requestId":id, "code":"access_denied", "error":"Not authorized"}
                }),
            );
        };
        let (result, ()) = tokio::join!(upload, peer);
        assert_eq!(
            result
                .unwrap_err()
                .downcast_ref::<HostError>()
                .unwrap()
                .code,
            "access_denied"
        );
        assert!(rx.is_empty());
    }

    #[tokio::test]
    async fn changed_source_never_sends_end() {
        let (client, mut rx) = client();
        let file = tempfile::tempfile().unwrap();
        file.set_len(1).unwrap();
        let source = File::from_std(file.try_clone().unwrap());
        let upload = client.upload_peer_file("/peer", "out", false, source, 1);
        let peer = async {
            let id = request_id(&mut rx).await;
            file.set_len(0).unwrap();
            client.transfers.reply(
                &client.route,
                &mut json!({
                    "type":"file.upload.update", "payload":{"requestId":id, "receivedBytes":0}
                }),
            );
        };
        let (result, ()) = tokio::join!(upload, peer);
        assert!(result.unwrap_err().to_string().contains("source changed"));
        let HostFrame::Binary(begin) = rx.try_recv().unwrap().frame else {
            panic!("Expected FileBegin");
        };
        assert!(matches!(
            decode_file_transfer_frame(&begin).unwrap(),
            FileTransferFrame::Begin { .. }
        ));
        assert!(rx.is_empty());
    }

    #[tokio::test]
    async fn wrong_receipt_cannot_complete_an_empty_upload() {
        let (client, mut rx) = client();
        let source = File::from_std(tempfile::tempfile().unwrap());
        let upload = client.upload_peer_file("/peer", "out", false, source, 0);
        let peer = async {
            let id = request_id(&mut rx).await;
            client.transfers.reply(
                &client.route,
                &mut json!({
                    "type":"file.upload.update", "payload":{"requestId":id, "receivedBytes":0}
                }),
            );
            rx.recv().await.unwrap();
            let HostFrame::Binary(end) = rx.recv().await.unwrap().frame else {
                panic!("Expected FileEnd");
            };
            assert_eq!(
                decode_file_transfer_frame(&end).unwrap(),
                FileTransferFrame::End { request_id: &id }
            );
            client.transfers.reply(
                &client.route,
                &mut json!({
                    "type":"file.upload.response", "payload":{"requestId":id, "error":null,
                        "file":null, "peerFile":{"path":"other", "size":0}}
                }),
            );
        };
        let (result, ()) = tokio::join!(upload, peer);
        assert!(result.unwrap_err().to_string().contains("receipt"));
    }

    #[tokio::test]
    async fn download_rejects_wrong_id_and_early_end() {
        for (wrong_id, reason) in [(true, "request ID"), (false, "declared size")] {
            let (client, mut rx) = client();
            let mut output = File::from_std(tempfile::tempfile().unwrap());
            let download = client.download_peer_file("/peer", "in", &mut output);
            let peer = async {
                let id = request_id(&mut rx).await;
                let begin = FileTransferFrame::Begin {
                    request_id: &id,
                    metadata: FileBeginMetadata {
                        mime: MIME.into(),
                        encoding: FileEncoding::Binary,
                        modified_at: String::new(),
                        size: 1,
                        revision: None,
                        file_name: None,
                    },
                };
                let end = FileTransferFrame::End {
                    request_id: if wrong_id { "other" } else { &id },
                };
                for frame in [begin, end] {
                    let bytes = encode_file_transfer_frame(&frame).unwrap();
                    client.transfers.binary(&client.route, bytes.into());
                }
            };
            let (result, ()) = tokio::join!(download, peer);
            assert!(result.unwrap_err().to_string().contains(reason));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_download_releases_its_channel() {
        let (client, _rx) = client();
        let mut output = File::from_std(tempfile::tempfile().unwrap());
        let error = client
            .download_peer_file("/peer", "in", &mut output)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(client.route.cancel.is_cancelled());
    }
}
