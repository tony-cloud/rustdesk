use std::{
    error::Error,
    future::pending,
    io,
    net::SocketAddr,
    time::{Duration, Instant},
};

use quiche::{Config, Connection, ConnectionId, PathEvent, RecvInfo, SendInfo};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::{
    io::{self as tokio_io, AsyncReadExt, AsyncWriteExt, DuplexStream},
    net::UdpSocket,
    sync::{mpsc, watch},
    task::JoinHandle,
    time,
};

pub const ALPN: &[u8] = b"rustdesk-relay/1";
pub const STREAM_ID: u64 = 0;
pub const STAGING: usize = 4096;
pub const STREAM_WINDOW: u64 = 8192;
const CONNECTION_WINDOW: u64 = 16384;
const MAX_UDP: usize = 1350;
pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
type Tuple = (SocketAddr, SocketAddr);

pub fn config(server: bool) -> Result<Config> {
    let mut config = Config::new(quiche::PROTOCOL_VERSION)?;
    config.set_application_protos(&[ALPN])?;
    config.set_max_idle_timeout(5000);
    config.set_max_recv_udp_payload_size(MAX_UDP);
    config.set_max_send_udp_payload_size(MAX_UDP);
    config.set_initial_max_data(CONNECTION_WINDOW);
    config.set_max_connection_window(CONNECTION_WINDOW);
    config.set_initial_max_stream_data_bidi_local(STREAM_WINDOW);
    config.set_initial_max_stream_data_bidi_remote(STREAM_WINDOW);
    config.set_max_stream_window(STREAM_WINDOW);
    config.set_initial_max_streams_bidi(u64::from(server));
    config.set_initial_max_streams_uni(0);
    config.enable_dgram(false, 0, 0);
    config.set_active_connection_id_limit(4);
    config.set_disable_active_migration(false);
    config.set_cc_algorithm(quiche::CongestionControlAlgorithm::CUBIC);
    config.enable_pacing(true);
    config.discover_pmtu(true);
    Ok(config)
}

fn connection_id() -> Result<ConnectionId<'static>> {
    let mut bytes = vec![0; quiche::MAX_CONN_ID_LEN];
    random(&mut bytes)?;
    Ok(ConnectionId::from_vec(bytes))
}

fn random(bytes: &mut [u8]) -> Result<()> {
    SystemRandom::new()
        .fill(bytes)
        .map_err(|_| "QUIC randomness unavailable".into())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub established: usize,
    pub failure: Option<String>,
    pub active: Option<Tuple>,
    pub unvalidated: Option<Tuple>,
    pub validated: Option<Tuple>,
    pub withheld: bool,
    pub spare_cid: bool,
    pub sent: usize,
    pub paced: usize,
    pub rtt: Duration,
    pub cwnd: usize,
    pub pmtu: usize,
    pub read_peak: usize,
    pub write_peak: usize,
}

pub struct Leg {
    pub app: DuplexStream,
    pub status: watch::Receiver<Status>,
    pub hold_candidate: watch::Sender<bool>,
    rebind: mpsc::Sender<UdpSocket>,
    pub closed: watch::Sender<bool>,
    task: JoinHandle<Result<()>>,
}

impl Leg {
    pub fn connect(
        socket: UdpSocket,
        relay: SocketAddr,
        dns: &str,
        mut config: Config,
    ) -> Result<Self> {
        let conn = quiche::connect(
            Some(dns),
            &connection_id()?,
            socket.local_addr()?,
            relay,
            &mut config,
        )?;
        Ok(Self::spawn(socket, Start::Connect(Box::new(conn))))
    }

    pub fn listen(socket: UdpSocket, config: Config) -> Self {
        Self::spawn(socket, Start::Listen(Box::new(config)))
    }

    fn spawn(socket: UdpSocket, start: Start) -> Self {
        let (app, driver) = tokio_io::duplex(STAGING);
        let (status_tx, status) = watch::channel(Status::default());
        let (hold_candidate, hold) = watch::channel(false);
        let (rebind, requests) = mpsc::channel(1);
        let (close, closed) = watch::channel(false);
        let mut controls = Controls {
            hold,
            closed,
            requests,
        };
        let task = tokio::spawn(async move {
            let conn = match start {
                Start::Connect(conn) => *conn,
                Start::Listen(mut config) => tokio::select! {
                    conn = time::timeout(Duration::from_secs(5), accept(&socket, &mut config)) => conn??,
                    _ = controls.closed.changed() => return Ok(()),
                },
            };
            let result = drive(socket, conn, driver, &status_tx, controls).await;
            if let Err(error) = &result {
                status_tx.send_modify(|status| status.failure = Some(error.to_string()));
            }
            result
        });
        Self {
            app,
            status,
            hold_candidate,
            rebind,
            closed: close,
            task,
        }
    }

    pub async fn rebind(&self, socket: UdpSocket) -> Result<()> {
        self.rebind.send(socket).await?;
        Ok(())
    }

    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    pub async fn join(self) -> Result<()> {
        self.task.await?
    }
}

enum Start {
    Connect(Box<Connection>),
    Listen(Box<Config>),
}

async fn accept(socket: &UdpSocket, config: &mut Config) -> Result<Connection> {
    let mut data = [0; MAX_UDP];
    let (len, from) = socket.recv_from(&mut data).await?;
    let to = socket.local_addr()?;
    let header = quiche::Header::from_slice(&mut data[..len], quiche::MAX_CONN_ID_LEN)?;
    if header.ty != quiche::Type::Initial || !from.ip().is_loopback() {
        return Err("unexpected initial loopback packet".into());
    }
    let mut conn = quiche::accept(&connection_id()?, None, to, from, config)?;
    conn.recv(&mut data[..len], RecvInfo { from, to })?;
    Ok(conn)
}

struct Controls {
    hold: watch::Receiver<bool>,
    closed: watch::Receiver<bool>,
    requests: mpsc::Receiver<UdpSocket>,
}

struct Packet {
    data: [u8; MAX_UDP],
    len: usize,
    info: SendInfo,
}

struct Block {
    bytes: [u8; STAGING],
    offset: usize,
    len: usize,
}

impl Block {
    fn new() -> Self {
        Self {
            bytes: [0; STAGING],
            offset: 0,
            len: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.offset == self.len
    }

    fn put(&mut self, len: usize) {
        self.len = len;
        self.offset = 0;
    }

    fn pending(&self) -> &[u8] {
        &self.bytes[self.offset..self.len]
    }
}

async fn drive(
    socket: UdpSocket,
    mut conn: Connection,
    app: DuplexStream,
    status: &watch::Sender<Status>,
    mut controls: Controls,
) -> Result<()> {
    let (mut app_reader, mut app_writer) = tokio_io::split(app);
    let mut outgoing = Block::new();
    let mut incoming = Block::new();
    let mut app_eof = false;
    let mut fin_sent = false;
    let mut received_fin = false;
    let mut app_shutdown = false;
    let mut active = (socket.local_addr()?, socket);
    let mut candidate = None::<(SocketAddr, UdpSocket)>;
    let mut packet = None::<Packet>;
    let mut active_rx = [0; MAX_UDP];
    let mut candidate_rx = [0; MAX_UDP];
    let mut observed = Status::default();

    loop {
        if *controls.closed.borrow() {
            return Ok(());
        }
        if conn.is_closed() || conn.is_draining() {
            return Err(format!(
                "QUIC closed: local={:?}, peer={:?}",
                conn.local_error(),
                conn.peer_error()
            )
            .into());
        }

        while let Some(event) = conn.path_event_next() {
            match event {
                PathEvent::New(local, peer) => observed.unvalidated = Some((local, peer)),
                PathEvent::Validated(local, peer) => {
                    observed.validated = Some((local, peer));
                    if observed.unvalidated == Some((local, peer)) {
                        observed.unvalidated = None;
                    }
                }
                PathEvent::FailedValidation(local, peer) => {
                    return Err(format!("validation failed for {local} to {peer}").into());
                }
                _ => (),
            }
        }

        if let Some((local, _)) = &candidate {
            let matched = observed
                .active
                .is_some_and(|(_, peer)| observed.validated == Some((*local, peer)));
            let old_packet = packet.as_ref().is_some_and(|p| p.info.from == active.0);
            if matched && !old_packet {
                conn.migrate_source(*local)?;
                conn.send_ack_eliciting()?;
                if let Some(next) = candidate.take() {
                    active = next;
                }
            }
        }

        if conn.is_established() {
            if observed.established == 0 {
                if conn.application_proto() != ALPN
                    || conn.is_in_early_data()
                    || conn.is_resumed()
                    || conn.dgram_max_writable_len().is_some()
                    || conn.peer_streams_left_uni() != 0
                    || (!conn.is_server() && conn.peer_cert().is_none())
                {
                    return Err("unexpected QUIC handshake parameters".into());
                }
                observed.established += 1;
            }
            if conn.readable().any(|id| id != STREAM_ID) {
                return Err("unexpected QUIC stream".into());
            }
            while conn.scids_left() > 0 {
                let mut token = [0; 16];
                random(&mut token)?;
                conn.new_scid(&connection_id()?, u128::from_be_bytes(token), false)?;
            }
            observed.spare_cid = conn.available_dcids() > 0;
            let path = conn.path_stats().find(|path| path.active);
            if let Some(path) = path {
                let tuple = (path.local_addr, path.peer_addr);
                observed.active = Some(tuple);
                observed.rtt = path.rtt;
                observed.cwnd = path.cwnd;
                observed.pmtu = path.pmtu;
                if conn.is_path_validated(tuple.0, tuple.1)? {
                    if !outgoing.is_empty() || (app_eof && !fin_sent) {
                        let fin = app_eof && outgoing.is_empty();
                        match conn.stream_send(STREAM_ID, outgoing.pending(), fin) {
                            Ok(written) => {
                                outgoing.offset += written;
                                fin_sent = fin;
                            }
                            Err(quiche::Error::Done) => (),
                            Err(error) => return Err(error.into()),
                        }
                    }
                    observed.withheld =
                        observed.unvalidated.is_some() && conn.stream_readable(STREAM_ID);
                    if observed.unvalidated.is_none()
                        && incoming.is_empty()
                        && conn.stream_readable(STREAM_ID)
                    {
                        match conn.stream_recv(STREAM_ID, &mut incoming.bytes) {
                            Ok((len, fin)) => {
                                incoming.put(len);
                                observed.read_peak = observed.read_peak.max(len);
                                received_fin = fin;
                            }
                            Err(quiche::Error::Done) => (),
                            Err(error) => return Err(error.into()),
                        }
                    }
                }
            }
        }
        if received_fin && incoming.is_empty() && !app_shutdown {
            app_writer.shutdown().await?;
            app_shutdown = true;
        }

        if packet.is_none() {
            let mut data = [0; MAX_UDP];
            let from = candidate.is_none().then_some(active.0);
            match conn.send_on_path(&mut data, from, None) {
                Ok((len, info)) => {
                    observed.paced += usize::from(info.at > Instant::now());
                    packet = Some(Packet { data, len, info });
                }
                Err(quiche::Error::Done) => (),
                Err(error) => return Err(error.into()),
            }
        }
        status.send_if_modified(|previous| {
            if *previous == observed {
                return false;
            }
            *previous = observed.clone();
            true
        });

        let read_candidate = candidate.as_ref().filter(|_| !*controls.hold.borrow());
        tokio::select! {
            result = active.1.recv_from(&mut active_rx) => {
                let (len, from) = result?;
                receive(&mut conn, &mut active_rx[..len], active.0, from)?;
            }
            result = receive_candidate(read_candidate, &mut candidate_rx) => {
                let (len, to, from) = result?;
                receive(&mut conn, &mut candidate_rx[..len], to, from)?;
            }
            result = send(&packet, &active, candidate.as_ref()) => {
                result?;
                observed.sent += 1;
                packet = None;
            }
            _ = wait_until(conn.timeout_instant()) => conn.on_timeout(),
            result = app_reader.read(&mut outgoing.bytes), if outgoing.is_empty() && !app_eof => {
                let read = result?;
                outgoing.put(read);
                observed.write_peak = observed.write_peak.max(read);
                app_eof = read == 0;
            }
            result = app_writer.write(incoming.pending()), if !incoming.is_empty() && observed.unvalidated.is_none() => {
                let written = result?;
                if written == 0 {
                    return Err(io::Error::from(io::ErrorKind::WriteZero).into());
                }
                incoming.offset += written;
            }
            _ = controls.hold.changed() => (),
            _ = controls.closed.changed() => return Ok(()),
            Some(socket) = controls.requests.recv(), if candidate.is_none() && observed.spare_cid => {
                let (_, peer) = observed.active.ok_or("missing active path")?;
                let local = socket.local_addr()?;
                conn.probe_path(local, peer)?;
                candidate = Some((local, socket));
            }
        }
    }
}

fn receive(conn: &mut Connection, data: &mut [u8], to: SocketAddr, from: SocketAddr) -> Result<()> {
    match conn.recv(data, RecvInfo { from, to }) {
        Ok(_) | Err(quiche::Error::Done) => Ok(()),
        Err(quiche::Error::TlsFail) => {
            eprintln!("QUIC TLS alert at {to}: {:?}", conn.local_error());
            Err(quiche::Error::TlsFail.into())
        }
        Err(error) => Err(error.into()),
    }
}

async fn receive_candidate(
    candidate: Option<&(SocketAddr, UdpSocket)>,
    data: &mut [u8],
) -> io::Result<(usize, SocketAddr, SocketAddr)> {
    match candidate {
        Some((local, socket)) => {
            let (len, from) = socket.recv_from(data).await?;
            Ok((len, *local, from))
        }
        None => pending().await,
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => time::sleep_until(deadline.into()).await,
        None => pending().await,
    }
}

async fn send(
    packet: &Option<Packet>,
    active: &(SocketAddr, UdpSocket),
    candidate: Option<&(SocketAddr, UdpSocket)>,
) -> Result<()> {
    let Some(packet) = packet else {
        return pending().await;
    };
    let socket = if packet.info.from == active.0 {
        &active.1
    } else {
        &candidate
            .filter(|(addr, _)| *addr == packet.info.from)
            .ok_or("no UDP socket for packet")?
            .1
    };
    wait_until(Some(packet.info.at)).await;
    if Instant::now() < packet.info.at {
        return Err("pacing timer woke early".into());
    }
    if socket
        .send_to(&packet.data[..packet.len], packet.info.to)
        .await?
        != packet.len
    {
        return Err("partial UDP send".into());
    }
    Ok(())
}
