//! The connection to the ASIAIR's image service (port 4800).
//!
//! Requests are JSON lines, as on the control services; replies are an
//! 80-byte header ([`scopinator_zwo::frame`]) and a payload. No verification
//! is needed here. Three things about this service shape the code:
//!
//! - **It resets a client that says nothing for about four seconds.** A
//!   `test_connection` goes out whenever nothing else has for the heartbeat
//!   interval. Its reply is a text frame and is thrown away.
//! - **A frame cannot be told from the one before by its header.** The
//!   header's image id is the same for every exposure, so a reply that comes
//!   after its request was given up on would be taken for the answer to the
//!   next one. A request that times out therefore closes the socket, and the
//!   connection is opened again. [`AirFrame::content_digest`] is there for
//!   callers to tell two frames apart by what is in them.
//! - **What the image file is has not been established.** An image arrives as
//!   a zip archive; its members are handed over as they are, by name.
//!
//! Protocol from `lib/main_image.py` of <https://github.com/cpius/air-control>.

use std::io::Read;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use scopinator_zwo::frame::{FrameHeader, HEADER_SIZE, PayloadKind};
use scopinator_zwo::reconnect::{ReconnectPolicy, stopped, unless_stopped};
use scopinator_zwo::stall::{QuietLimit, write_within};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::connection::control::LinkState;
use crate::error::AsiairError;

/// The id the app gives its image requests, echoed in byte 15 of the reply.
const ID_IMAGE: u8 = 0;
/// The id of the heartbeat; a reply carrying it is not an image.
const ID_HEARTBEAT: u8 = 1;

/// What the service answers a heartbeat with.
const HEARTBEAT_REPLY: &str = "server connected!";

/// What the service says in place of an image when it has none.
const NO_IMAGE: &str = "there is no image now";

/// How an [`ImageConnection`] behaves.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ImageConfig {
    /// How long opening the socket may take.
    pub connect_timeout: Duration,
    /// How long a write may wait for the ASIAIR to take it.
    pub write_timeout: Duration,
    /// How long the ASIAIR may send nothing, once it has sent something,
    /// before the socket is taken for dead. The heartbeat's replies are what
    /// breaks the silence, so this must be longer than the heartbeat.
    pub receive_timeout: Option<Duration>,
    /// `test_connection` is sent whenever nothing else has been for this
    /// long. The ASIAIR resets a client that is silent for about 4 s.
    pub heartbeat: Duration,
    /// The largest payload accepted, in bytes. A reply that announces more
    /// is refused before any of it is read.
    pub max_payload: u32,
    /// The most an archive may inflate to, over all its members.
    pub max_inflated: u64,
}

impl Default for ImageConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(10),
            receive_timeout: Some(Duration::from_secs(30)),
            // Inside the four seconds, with room for a slow write.
            heartbeat: Duration::from_secs(3),
            // A 62-megapixel sensor at 16 bits is 124 MB before compression.
            max_payload: 256 * 1024 * 1024,
            max_inflated: 512 * 1024 * 1024,
        }
    }
}

/// One file of an image reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AirFile {
    /// Its name in the archive; empty for a payload that was not an archive.
    pub name: String,
    pub data: Bytes,
}

/// An image reply: its header, and its payload as files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AirFrame {
    pub header: FrameHeader,
    /// The members of the archive, in its order; or the payload itself, as
    /// one unnamed file, when it was not an archive.
    pub files: Vec<AirFile>,
}

impl AirFrame {
    /// A number that differs between two frames with different contents,
    /// from a sample of their bytes. Two exposures never give the same one
    /// (their noise differs); the same frame served twice does.
    pub fn content_digest(&self) -> u64 {
        // FNV-1a over each file's name, length and up to 64 KiB of its
        // bytes taken at even steps.
        const SAMPLES: usize = 64 * 1024;
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |byte: u8| {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        };
        for file in &self.files {
            file.name.bytes().for_each(&mut mix);
            (file.data.len() as u64)
                .to_le_bytes()
                .into_iter()
                .for_each(&mut mix);
            let step = (file.data.len() / SAMPLES).max(1);
            file.data.iter().step_by(step).copied().for_each(&mut mix);
        }
        hash
    }
}

type Reply = oneshot::Sender<Result<AirFrame, AsiairError>>;

/// A request for the current image, on its way to the socket.
struct Request {
    reply: Reply,
    timeout: Duration,
}

/// The ASIAIR's image socket, kept open. See the [module](self).
pub struct ImageConnection {
    requests: mpsc::Sender<Request>,
    state: watch::Receiver<LinkState>,
    shutdown: watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ImageConnection {
    /// Open the socket. This first attempt is not retried; once it has
    /// succeeded the connection looks after itself.
    pub async fn connect(addr: SocketAddr, config: ImageConfig) -> Result<Self, AsiairError> {
        let socket = open(addr, &config).await?;
        // One request at a time: a second waits here for the first.
        let (requests_tx, requests_rx) = mpsc::channel(1);
        let (state_tx, state_rx) = watch::channel(LinkState::Ready);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let actor = Actor {
            addr,
            config,
            requests: requests_rx,
            state: state_tx,
            shutdown: shutdown_rx,
        };
        let task = tokio::spawn(actor.run(socket));
        Ok(Self {
            requests: requests_tx,
            state: state_rx,
            shutdown: shutdown_tx,
            task: tokio::sync::Mutex::new(Some(task)),
        })
    }

    /// Fetch the frame the ASIAIR holds now (`get_current_img`): the last
    /// exposure of the main camera, on whichever page the app or a client
    /// has put it.
    ///
    /// [`AsiairError::NoImage`] when it holds none. A full frame is many
    /// megabytes over Wi-Fi, so `timeout` should allow for that; when it
    /// runs out the socket is closed and opened again (see the
    /// [module](self)), and this returns [`AsiairError::Timeout`].
    pub async fn current_image(&self, timeout: Duration) -> Result<AirFrame, AsiairError> {
        if *self.state.borrow() != LinkState::Ready {
            return Err(AsiairError::Disconnected);
        }
        let (tx, rx) = oneshot::channel();
        let request = Request { reply: tx, timeout };
        if self.requests.send(request).await.is_err() {
            return Err(AsiairError::Disconnected);
        }
        // The task enforces the timeout, since it must close the socket. A
        // request that reached the queue just as the socket went is not
        // left to wait for the next one.
        let mut state = self.state.clone();
        tokio::select! {
            biased;
            reply = rx => reply.unwrap_or(Err(AsiairError::Disconnected)),
            _ = state.wait_for(|state| *state != LinkState::Ready) => Err(AsiairError::Disconnected),
        }
    }

    /// Where the connection is now.
    pub fn state(&self) -> LinkState {
        *self.state.borrow()
    }

    /// The state as a channel, for waiting on a change.
    pub fn watch_state(&self) -> watch::Receiver<LinkState> {
        self.state.clone()
    }

    /// Close the socket and wait until it is closed.
    pub async fn shutdown(&self) {
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.lock().await.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ImageConnection {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

async fn open(addr: SocketAddr, config: &ImageConfig) -> std::io::Result<TcpStream> {
    let stream = tokio::time::timeout(config.connect_timeout, TcpStream::connect(addr))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the ASIAIR took too long over connecting",
            )
        })??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

fn request_line(id: u8, method: &str) -> String {
    format!("{{\"id\":{id},\"method\":\"{method}\"}}\r\n")
}

/// One reply as it came off the socket.
struct RawFrame {
    header: FrameHeader,
    payload: Bytes,
}

/// Read replies and pass them on until the socket fails. Reading is done
/// here, in a task of its own, because a header or payload half read cannot
/// be abandoned and picked up again.
async fn read_frames(
    read: impl AsyncRead + Unpin,
    max_payload: u32,
    frames: mpsc::Sender<Result<RawFrame, String>>,
) {
    let mut read = read;
    loop {
        let frame = read_frame(&mut read, max_payload).await;
        let failed = frame.is_err();
        if frames.send(frame).await.is_err() || failed {
            return;
        }
    }
}

async fn read_frame(
    read: &mut (impl AsyncRead + Unpin),
    max_payload: u32,
) -> Result<RawFrame, String> {
    let mut raw = [0u8; HEADER_SIZE];
    read.read_exact(&mut raw)
        .await
        .map_err(|e| format!("reading a header: {e}"))?;
    let header = FrameHeader::parse(&raw);
    if !header.has_valid_magic() {
        return Err(format!("a header with magic {:#06x}", header.magic));
    }
    if header.size > max_payload {
        return Err(format!(
            "a payload of {} bytes, over the limit of {max_payload}",
            header.size
        ));
    }
    let mut payload = vec![0u8; header.size as usize];
    read.read_exact(&mut payload)
        .await
        .map_err(|e| format!("reading a payload of {} bytes: {e}", header.size))?;
    Ok(RawFrame {
        header,
        payload: Bytes::from(payload),
    })
}

/// Whether a reply is the answer to a heartbeat: by its id, and also by
/// its text, should a firmware not echo the id on a text reply.
fn is_heartbeat_reply(frame: &RawFrame) -> bool {
    frame.header.request_id == ID_HEARTBEAT
        || (frame.header.payload_kind() == PayloadKind::Text
            && frame.payload.as_ref() == HEARTBEAT_REPLY.as_bytes())
}

/// Turn a reply to an image request into what the caller gets.
fn interpret(frame: RawFrame, max_inflated: u64) -> Result<AirFrame, AsiairError> {
    let RawFrame { header, payload } = frame;
    match header.payload_kind() {
        PayloadKind::ErrorText => {
            let text = String::from_utf8_lossy(&payload).trim().to_string();
            if text == NO_IMAGE {
                Err(AsiairError::NoImage)
            } else {
                Err(AsiairError::ImageRequest(text))
            }
        }
        PayloadKind::Text => Err(AsiairError::ImagePayload(format!(
            "text where an image was expected: {}",
            String::from_utf8_lossy(&payload).trim()
        ))),
        PayloadKind::Zip => Ok(AirFrame {
            header,
            files: unzip(&payload, max_inflated)?,
        }),
        // Not an archive (or a kind not known): the bytes as they are.
        PayloadKind::Raw | PayloadKind::Jpeg | PayloadKind::Unknown => Ok(AirFrame {
            header,
            files: vec![AirFile {
                name: String::new(),
                data: payload,
            }],
        }),
    }
}

/// The members of a zip archive, inflated, `limit` bytes at most in all.
fn unzip(archive: &[u8], limit: u64) -> Result<Vec<AirFile>, AsiairError> {
    let bad = |e: &dyn std::fmt::Display| AsiairError::ImagePayload(format!("zip: {e}"));
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive)).map_err(|e| bad(&e))?;
    let mut files = Vec::with_capacity(zip.len());
    let mut left = limit;
    for index in 0..zip.len() {
        let entry = zip.by_index(index).map_err(|e| bad(&e))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().map_err(|e| bad(&e))?.into_owned();
        let mut data = Vec::new();
        entry
            .take(left + 1)
            .read_to_end(&mut data)
            .map_err(|e| bad(&e))?;
        if data.len() as u64 > left {
            return Err(bad(&format!(
                "the archive inflates to more than {limit} bytes"
            )));
        }
        left -= data.len() as u64;
        files.push(AirFile {
            name,
            data: Bytes::from(data),
        });
    }
    if files.is_empty() {
        return Err(bad(&"the archive has no files"));
    }
    Ok(files)
}

/// Why a socket's time ended.
enum Ended {
    Shutdown,
    Lost(String),
}

/// The task behind an [`ImageConnection`].
struct Actor {
    addr: SocketAddr,
    config: ImageConfig,
    requests: mpsc::Receiver<Request>,
    state: watch::Sender<LinkState>,
    shutdown: watch::Receiver<bool>,
}

impl Actor {
    async fn run(mut self, first: TcpStream) {
        let mut socket = Some(first);
        let mut policy = ReconnectPolicy::with_jitter(Duration::ZERO);
        loop {
            let current = match socket.take() {
                Some(socket) => socket,
                None => {
                    let wait = policy.next_backoff();
                    let mut shutdown = self.shutdown.clone();
                    if unless_stopped(&mut shutdown, tokio::time::sleep(wait))
                        .await
                        .is_none()
                    {
                        break;
                    }
                    match unless_stopped(&mut shutdown, open(self.addr, &self.config)).await {
                        None => break,
                        Some(Ok(socket)) => {
                            self.fail_queued();
                            let _ = self.state.send(LinkState::Ready);
                            socket
                        }
                        Some(Err(e)) => {
                            debug!("could not reconnect to the ASIAIR's image service: {e}");
                            continue;
                        }
                    }
                }
            };
            policy.reset();
            match self.serve(current).await {
                Ended::Shutdown => break,
                Ended::Lost(why) => {
                    warn!("lost the ASIAIR's image service at {}: {why}", self.addr);
                    let _ = self.state.send(LinkState::Reconnecting);
                    self.fail_queued();
                }
            }
        }
        let _ = self.state.send(LinkState::Closed);
        self.fail_queued();
    }

    /// Requests made of a socket that has gone get no answer from it.
    fn fail_queued(&mut self) {
        while let Ok(stale) = self.requests.try_recv() {
            let _ = stale.reply.send(Err(AsiairError::Disconnected));
        }
    }

    /// Run one socket until it fails, a request times out, or the
    /// connection is shut down.
    async fn serve(&mut self, socket: TcpStream) -> Ended {
        let (read, mut writer) = socket.into_split();
        let read: Box<dyn AsyncRead + Send + Unpin> = match self.config.receive_timeout {
            Some(limit) => Box::new(QuietLimit::new(read, limit)),
            None => Box::new(read),
        };
        let (frames_tx, mut frames) = mpsc::channel(2);
        let reader = tokio::spawn(read_frames(read, self.config.max_payload, frames_tx));

        let mut shutdown = self.shutdown.clone();
        let mut last_sent = Instant::now();
        // The request in flight, and when it is given up.
        let mut waiting: Option<(Reply, Instant, Duration)> = None;
        let ended = loop {
            let give_up = waiting.as_ref().map(|(_, deadline, _)| *deadline);
            tokio::select! {
                biased;
                () = stopped(&mut shutdown) => break Ended::Shutdown,
                frame = frames.recv() => match frame {
                    Some(Ok(frame)) => {
                        let id = frame.header.request_id;
                        if is_heartbeat_reply(&frame) {
                            continue;
                        }
                        match waiting.take() {
                            Some((reply, _, _)) => {
                                let _ = reply.send(interpret(frame, self.config.max_inflated));
                            }
                            None => debug!("an image reply (id {id}) nobody asked for"),
                        }
                    }
                    Some(Err(why)) => break Ended::Lost(why),
                    None => break Ended::Lost("the reader stopped".into()),
                },
                request = self.requests.recv(), if waiting.is_none() => match request {
                    Some(request) => {
                        let line = request_line(ID_IMAGE, "get_current_img");
                        if let Err(e) = send(&mut writer, &line, self.config.write_timeout).await {
                            let _ = request.reply.send(Err(AsiairError::Disconnected));
                            break Ended::Lost(e.to_string());
                        }
                        last_sent = Instant::now();
                        waiting = Some((request.reply, last_sent + request.timeout, request.timeout));
                    }
                    // Every handle is gone.
                    None => break Ended::Shutdown,
                },
                () = sleep_until(give_up) => {
                    // The reply may still come, and would be taken for the
                    // next request's: this socket cannot be used again.
                    if let Some((reply, _, after)) = waiting.take() {
                        let _ = reply.send(Err(AsiairError::Timeout {
                            method: "get_current_img".to_string(),
                            after,
                        }));
                    }
                    break Ended::Lost("an image request timed out".into());
                }
                () = tokio::time::sleep_until(last_sent + self.config.heartbeat) => {
                    let line = request_line(ID_HEARTBEAT, "test_connection");
                    if let Err(e) = send(&mut writer, &line, self.config.write_timeout).await {
                        break Ended::Lost(e.to_string());
                    }
                    last_sent = Instant::now();
                }
            }
        };
        if let Some((reply, _, _)) = waiting.take() {
            let _ = reply.send(Err(AsiairError::Disconnected));
        }
        reader.abort();
        let _ = writer.shutdown().await;
        ended
    }
}

async fn send(writer: &mut OwnedWriteHalf, line: &str, limit: Duration) -> std::io::Result<()> {
    write_within(writer, line.as_bytes(), limit).await
}

/// Sleep until `at`, or for ever when there is nothing to wait for.
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn header(data_type: u8, size: u32) -> FrameHeader {
        let mut raw = [0u8; HEADER_SIZE];
        raw[0..2].copy_from_slice(&0x03C3u16.to_be_bytes());
        raw[6..10].copy_from_slice(&size.to_be_bytes());
        raw[14] = data_type;
        FrameHeader::parse(&raw)
    }

    fn raw(data_type: u8, payload: &[u8]) -> RawFrame {
        RawFrame {
            header: header(data_type, payload.len() as u32),
            payload: Bytes::copy_from_slice(payload),
        }
    }

    fn archive(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in members {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    const LIMIT: u64 = 1024 * 1024;

    #[test]
    fn an_archive_comes_back_as_its_members_in_order() {
        let zip = archive(&[("raw_data", b"pixels"), ("info.txt", b"notes")]);
        let frame = interpret(raw(3, &zip), LIMIT).unwrap();
        assert_eq!(frame.files.len(), 2);
        assert_eq!(frame.files[0].name, "raw_data");
        assert_eq!(&frame.files[0].data[..], b"pixels");
        assert_eq!(frame.files[1].name, "info.txt");
        assert_eq!(&frame.files[1].data[..], b"notes");
    }

    #[test]
    fn a_payload_that_is_not_an_archive_is_one_unnamed_file() {
        let frame = interpret(raw(2, b"\x01\x02\x03"), LIMIT).unwrap();
        assert_eq!(frame.files.len(), 1);
        assert_eq!(frame.files[0].name, "");
        assert_eq!(&frame.files[0].data[..], b"\x01\x02\x03");
    }

    #[test]
    fn no_image_is_told_from_other_refusals_and_from_text() {
        assert!(matches!(
            interpret(raw(1, b"there is no image now"), LIMIT),
            Err(AsiairError::NoImage)
        ));
        match interpret(raw(1, b"unknown mothod"), LIMIT) {
            Err(AsiairError::ImageRequest(text)) => assert_eq!(text, "unknown mothod"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            interpret(raw(0, b"server connected!"), LIMIT),
            Err(AsiairError::ImagePayload(_))
        ));
    }

    #[test]
    fn a_damaged_or_empty_archive_is_an_error() {
        assert!(matches!(
            interpret(raw(3, b"not a zip"), LIMIT),
            Err(AsiairError::ImagePayload(_))
        ));
        let empty = archive(&[]);
        assert!(matches!(
            interpret(raw(3, &empty), LIMIT),
            Err(AsiairError::ImagePayload(_))
        ));
    }

    #[test]
    fn an_archive_that_inflates_past_the_limit_is_refused() {
        // Zeros compress to almost nothing.
        let zeros = vec![0u8; 100_000];
        let zip = archive(&[("a", &zeros), ("b", &zeros)]);
        assert!(zip.len() < 10_000);
        assert!(interpret(raw(3, &zip), 250_000).is_ok());
        // The limit is on all members together.
        assert!(matches!(
            interpret(raw(3, &zip), 150_000),
            Err(AsiairError::ImagePayload(_))
        ));
    }

    fn frame_of(files: &[(&str, &[u8])]) -> AirFrame {
        AirFrame {
            header: header(3, 0),
            files: files
                .iter()
                .map(|(name, data)| AirFile {
                    name: name.to_string(),
                    data: Bytes::copy_from_slice(data),
                })
                .collect(),
        }
    }

    #[test]
    fn the_digest_follows_the_contents() {
        let one = frame_of(&[("raw_data", b"abcdef")]);
        assert_eq!(one.content_digest(), one.clone().content_digest());
        assert_ne!(
            one.content_digest(),
            frame_of(&[("raw_data", b"abcdeg")]).content_digest()
        );
        assert_ne!(
            one.content_digest(),
            frame_of(&[("other", b"abcdef")]).content_digest()
        );
        assert_ne!(
            one.content_digest(),
            frame_of(&[("raw_data", b"abcdef"), ("x", b"")]).content_digest()
        );
    }

    #[test]
    fn the_digest_of_a_large_frame_sees_a_change_in_its_noise() {
        // Two exposures differ all over, not in one byte: every pixel's
        // noise is its own.
        let first: Vec<u8> = (0..4_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
        let second: Vec<u8> = (0..4_000_000u32).map(|i| (i * 37 % 251) as u8).collect();
        assert_ne!(
            frame_of(&[("raw_data", &first)]).content_digest(),
            frame_of(&[("raw_data", &second)]).content_digest()
        );
    }

    #[test]
    fn a_heartbeat_reply_is_known_by_its_id_or_its_text() {
        let mut by_id = raw(0, b"anything");
        assert!(!is_heartbeat_reply(&by_id));
        let mut bytes = [0u8; HEADER_SIZE];
        bytes[0..2].copy_from_slice(&0x03C3u16.to_be_bytes());
        bytes[15] = ID_HEARTBEAT;
        by_id.header = FrameHeader::parse(&bytes);
        assert!(is_heartbeat_reply(&by_id));
        assert!(is_heartbeat_reply(&raw(0, b"server connected!")));
        // An image is never taken for one, whatever its bytes.
        assert!(!is_heartbeat_reply(&raw(3, b"server connected!")));
    }

    #[tokio::test]
    async fn a_reply_over_the_limit_is_refused_before_it_is_read() {
        let mut raw = [0u8; HEADER_SIZE];
        raw[0..2].copy_from_slice(&0x03C3u16.to_be_bytes());
        raw[6..10].copy_from_slice(&1_000_001u32.to_be_bytes());
        // Only the header is there to read: asking for the payload would hang.
        let error = read_frame(&mut &raw[..], 1_000_000)
            .await
            .err()
            .expect("refused");
        assert!(error.contains("over the limit"), "{error}");
    }

    #[tokio::test]
    async fn a_reply_with_the_wrong_magic_is_refused() {
        let raw = [0u8; HEADER_SIZE];
        let error = read_frame(&mut &raw[..], 1_000_000)
            .await
            .err()
            .expect("refused");
        assert!(error.contains("magic"), "{error}");
    }
}
