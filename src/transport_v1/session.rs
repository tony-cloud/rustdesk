use super::authority::AuthorityCheck;
use hbb_common::{
    anyhow,
    bytes::Bytes,
    bytes_codec::MAX_FRAME_LENGTH,
    sodiumoxide::crypto::secretbox::MACBYTES,
    stream::QuicRecordSink,
    thiserror,
    tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore, TryAcquireError},
    transport_v1::quic::LegControl,
    ResultType, Stream,
};
use std::{collections::VecDeque, future, io, sync::Arc};

#[derive(Clone, Copy)]
pub(crate) enum RecordClass {
    Ordinary,
    Control,
    Recovery,
}

const CONTROL_BYTES: usize = 32 * 1024;
const RECOVERY_CONTROL_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum ReserveError {
    #[error("QUIC record budget is full")]
    Full,
    #[error("QUIC record exceeds its byte budget")]
    TooLarge,
    #[error("QUIC session is closed")]
    Closed,
}

struct Credit {
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    max_bytes: usize,
}

impl Credit {
    fn new(slots: usize, bytes: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(slots)),
            bytes: Arc::new(Semaphore::new(bytes)),
            max_bytes: bytes,
        }
    }
}

struct Budget {
    ordinary: Credit,
    control: Credit,
    recovery: Option<Credit>,
    leg: LegControl,
}

#[derive(Clone)]
pub(crate) struct RecordBudget(Arc<Budget>);

pub(crate) struct RecordPermit {
    budget: Arc<Budget>,
    class: RecordClass,
    _slot: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
    plaintext_bound: usize,
    charged_bytes: usize,
    #[cfg(test)]
    retained_bytes: usize,
}

impl RecordBudget {
    pub(crate) fn for_stream(stream: &Stream) -> ResultType<Self> {
        Self::for_files(stream, false)
    }

    pub(crate) fn for_files(stream: &Stream, recovery: bool) -> ResultType<Self> {
        let leg = stream
            .quic_control()
            .filter(|leg| !leg.is_closed() && stream.is_secured())
            .ok_or_else(|| anyhow::anyhow!("QUIC record budget needs a live encrypted leg"))?;
        Ok(Self(Arc::new(Budget {
            ordinary: Credit::new(64, 8 * 1024 * 1024),
            control: if recovery {
                Credit::new(6, CONTROL_BYTES - 2 * RECOVERY_CONTROL_BYTES)
            } else {
                Credit::new(8, CONTROL_BYTES)
            },
            recovery: recovery.then(|| Credit::new(2, 2 * RECOVERY_CONTROL_BYTES)),
            leg: leg.clone(),
        })))
    }

    pub(crate) fn check_open(&self) -> Result<(), ReserveError> {
        if self.0.leg.is_closed() {
            Err(ReserveError::Closed)
        } else {
            Ok(())
        }
    }

    pub(crate) fn check_stream(&self, stream: &Stream) -> ResultType<()> {
        self.check_open()?;
        if !stream.is_secured()
            || stream.quic_control().map(LegControl::stable_id) != Some(self.0.leg.stable_id())
        {
            anyhow::bail!("QUIC record budget belongs to another leg");
        }
        Ok(())
    }

    pub(super) fn check_application_permit(
        &self,
        permit: &RecordPermit,
        retained: usize,
        plaintext: usize,
    ) -> Result<(), ReserveError> {
        self.check_open()?;
        if !Arc::ptr_eq(&permit.budget, &self.0) || matches!(permit.class, RecordClass::Recovery) {
            return Err(ReserveError::Closed);
        }
        if plaintext > permit.plaintext_bound || retained > permit.charged_bytes {
            return Err(ReserveError::TooLarge);
        }
        Ok(())
    }

    /// Reserve before retaining `retained_bytes` of work or serializing up to `plaintext_bound`.
    pub(crate) fn try_reserve(
        &self,
        class: RecordClass,
        retained_bytes: usize,
        plaintext_bound: usize,
    ) -> Result<RecordPermit, ReserveError> {
        self.check_open()?;
        let credit = match class {
            RecordClass::Ordinary => &self.0.ordinary,
            RecordClass::Control => &self.0.control,
            RecordClass::Recovery => self.0.recovery.as_ref().ok_or(ReserveError::Closed)?,
        };
        let ciphertext = plaintext_bound
            .checked_add(MACBYTES)
            .filter(|&bytes| bytes <= MAX_FRAME_LENGTH)
            .ok_or(ReserveError::TooLarge)?;
        let wire = ciphertext.checked_add(4).ok_or(ReserveError::TooLarge)?;
        let charged_bytes = retained_bytes.max(wire);
        if matches!(class, RecordClass::Recovery) && charged_bytes > RECOVERY_CONTROL_BYTES {
            return Err(ReserveError::TooLarge);
        }
        if charged_bytes > credit.max_bytes {
            return Err(ReserveError::TooLarge);
        }
        let slot = Arc::clone(&credit.slots)
            .try_acquire_owned()
            .map_err(reserve_error)?;
        let bytes = Arc::clone(&credit.bytes)
            .try_acquire_many_owned(
                u32::try_from(charged_bytes).map_err(|_| ReserveError::TooLarge)?,
            )
            .map_err(reserve_error)?;
        Ok(RecordPermit {
            budget: Arc::clone(&self.0),
            class,
            _slot: slot,
            _bytes: bytes,
            plaintext_bound,
            charged_bytes,
            #[cfg(test)]
            retained_bytes,
        })
    }
}

impl RecordPermit {
    pub(super) fn is_ordinary(&self) -> bool {
        matches!(self.class, RecordClass::Ordinary)
    }

    pub(crate) fn expand_ordinary(
        &mut self,
        retained: usize,
        plaintext: usize,
    ) -> Result<(), ReserveError> {
        if self.budget.leg.is_closed() {
            return Err(ReserveError::Closed);
        }
        let credit = &self.budget.ordinary;
        if !matches!(self.class, RecordClass::Ordinary) {
            return Err(ReserveError::TooLarge);
        }
        let plaintext = self.plaintext_bound.max(plaintext);
        let ciphertext = plaintext
            .checked_add(MACBYTES)
            .filter(|&n| n <= MAX_FRAME_LENGTH)
            .ok_or(ReserveError::TooLarge)?;
        let charged = retained.max(ciphertext.checked_add(4).ok_or(ReserveError::TooLarge)?);
        if charged > credit.max_bytes {
            return Err(ReserveError::TooLarge);
        }
        if charged > self.charged_bytes {
            let additional =
                u32::try_from(charged - self.charged_bytes).map_err(|_| ReserveError::TooLarge)?;
            let extra = Arc::clone(&credit.bytes)
                .try_acquire_many_owned(additional)
                .map_err(reserve_error)?;
            self._bytes.merge(extra);
            self.charged_bytes = charged;
        }
        #[cfg(test)]
        {
            self.retained_bytes = self.retained_bytes.max(retained);
        }
        self.plaintext_bound = plaintext;
        Ok(())
    }
}

fn reserve_error(error: TryAcquireError) -> ReserveError {
    match error {
        TryAcquireError::Closed => ReserveError::Closed,
        TryAcquireError::NoPermits => ReserveError::Full,
    }
}

struct Pending<W, F> {
    permit: RecordPermit,
    work: W,
    fence: F,
}

struct Committed {
    ciphertext: Bytes,
    permit: RecordPermit,
    done: oneshot::Sender<io::Result<Handoff>>,
}

type Handoff = oneshot::Sender<Committed>;

struct InFlight<F> {
    fence: F,
    done: oneshot::Receiver<io::Result<Handoff>>,
    #[cfg(test)]
    buffers: BufferSizes,
}

#[cfg(test)]
#[derive(Debug)]
struct BufferSizes {
    retained: usize,
    plaintext: usize,
    ciphertext: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Commit {
    Idle,
    Busy,
    Discarded,
    Started,
}

pub(crate) struct SessionWriter<W, F> {
    budget: RecordBudget,
    queue: VecDeque<Pending<W, F>>,
    handoff: Option<Handoff>,
    in_flight: Option<InFlight<F>>,
}

pub(crate) struct RecordWriter {
    sink: QuicRecordSink,
    inbox: oneshot::Receiver<Committed>,
    leg: LegControl,
}

impl<W, F> SessionWriter<W, F> {
    pub(crate) fn start(stream: &mut Stream) -> ResultType<(Self, RecordWriter)> {
        let budget = RecordBudget::for_stream(stream)?;
        Self::start_with_budget(stream, budget)
    }

    pub(crate) fn start_with_budget(
        stream: &mut Stream,
        budget: RecordBudget,
    ) -> ResultType<(Self, RecordWriter)> {
        budget.check_stream(stream)?;
        let leg = budget.0.leg.clone();
        let sink = stream.begin_quic_session_writer()?;
        let (handoff, inbox) = oneshot::channel();
        Ok((
            Self {
                budget,
                queue: VecDeque::new(),
                handoff: Some(handoff),
                in_flight: None,
            },
            RecordWriter { sink, inbox, leg },
        ))
    }

    pub(crate) fn budget(&self) -> RecordBudget {
        self.budget.clone()
    }

    pub(crate) fn offer(&mut self, permit: RecordPermit, work: W, fence: F) -> ResultType<()> {
        if !Arc::ptr_eq(&permit.budget, &self.budget.0) {
            anyhow::bail!("QUIC record permit belongs to another session");
        }
        if !self.inbound_allowed() {
            return Err(ReserveError::Closed.into());
        }
        self.queue.push_back(Pending {
            permit,
            work,
            fence,
        });
        Ok(())
    }

    pub(crate) fn discard_uncommitted(&mut self, mut current: impl FnMut(&F) -> bool) {
        self.queue.retain(|pending| current(&pending.fence));
    }

    pub(crate) fn in_flight_fence(&self) -> Option<&F> {
        self.in_flight.as_ref().map(|record| &record.fence)
    }

    pub(crate) fn commit_next(
        &mut self,
        stream: &mut Stream,
        current: impl FnMut(&F) -> bool,
        encode: impl FnOnce(W) -> ResultType<Vec<u8>>,
    ) -> ResultType<Commit> {
        self.commit_next_fenced(stream, None, current, encode)
    }

    pub(crate) fn commit_next_fenced(
        &mut self,
        stream: &mut Stream,
        authority: Option<&AuthorityCheck>,
        mut current: impl FnMut(&F) -> bool,
        encode: impl FnOnce(W) -> ResultType<Vec<u8>>,
    ) -> ResultType<Commit> {
        let leg = &self.budget.0.leg;
        if leg.is_closed() {
            return Err(ReserveError::Closed.into());
        }
        if stream.quic_control().map(LegControl::stable_id) != Some(leg.stable_id()) {
            anyhow::bail!("QUIC record writer belongs to another leg");
        }
        if self.in_flight.is_some() {
            return Ok(Commit::Busy);
        }
        self.queue.retain(|item| current(&item.fence));
        let next = match self
            .queue
            .iter()
            .position(|item| matches!(item.permit.class, RecordClass::Recovery))
            .or_else(|| {
                self.queue
                    .iter()
                    .position(|item| matches!(item.permit.class, RecordClass::Control))
            }) {
            Some(index) => self.queue.remove(index),
            None => self.queue.pop_front(),
        };
        let Some(Pending {
            permit,
            work,
            fence,
        }) = next
        else {
            return Ok(Commit::Idle);
        };
        let plaintext = encode(work)?;
        if plaintext.len() > permit.plaintext_bound || plaintext.capacity() > permit.charged_bytes {
            return Err(ReserveError::TooLarge.into());
        }
        let submit = || {
            if leg.is_closed() {
                return Err(ReserveError::Closed.into());
            }
            if !current(&fence) {
                return Ok(Commit::Discarded);
            }
            let handoff = self.handoff.take().ok_or_else(closed)?;
            let (done, receipt) = oneshot::channel();
            let ciphertext = stream.encrypt_quic_record(&plaintext)?;
            if ciphertext.capacity() > permit.charged_bytes {
                leg.close();
                return Err(ReserveError::TooLarge.into());
            }
            #[cfg(test)]
            let buffers = BufferSizes {
                retained: permit.retained_bytes,
                plaintext: plaintext.capacity(),
                ciphertext: ciphertext.capacity(),
            };
            drop(plaintext);
            if handoff
                .send(Committed {
                    ciphertext: ciphertext.into(),
                    permit,
                    done,
                })
                .is_err()
            {
                leg.close();
                return Err(ReserveError::Closed.into());
            }
            self.in_flight = Some(InFlight {
                fence,
                done: receipt,
                #[cfg(test)]
                buffers,
            });
            Ok(Commit::Started)
        };
        match authority {
            Some(check) => check
                .with_current(|_| submit())
                .ok_or(ReserveError::Closed)?,
            None => submit(),
        }
    }

    pub(crate) async fn write_done(&mut self) -> io::Result<F> {
        let Some(pending) = self.in_flight.as_mut() else {
            return future::pending().await;
        };
        let result = (&mut pending.done).await;
        let Some(record) = self.in_flight.take() else {
            return Err(closed());
        };
        self.handoff = Some(result.map_err(|_| closed())??);
        Ok(record.fence)
    }

    /// Check on the session owner immediately before dispatching a buffered inbound record.
    pub(crate) fn inbound_allowed(&self) -> bool {
        !self.budget.0.leg.is_closed()
    }

    pub(crate) fn close(&mut self) {
        self.budget.0.leg.close();
        self.queue.clear();
    }
}

impl<W, F> Drop for SessionWriter<W, F> {
    fn drop(&mut self) {
        self.budget.0.leg.close();
    }
}

impl RecordWriter {
    pub(crate) async fn run(mut self) {
        loop {
            let record = hbb_common::tokio::select! {
                biased;
                _ = self.leg.closed() => return,
                record = &mut self.inbox => record,
            };
            let Ok(Committed {
                ciphertext,
                permit,
                done,
            }) = record
            else {
                return;
            };
            let result = hbb_common::tokio::select! {
                biased;
                _ = self.leg.closed() => Err(closed()),
                result = self.sink.send_record(ciphertext) => result,
            };
            let failed = result.is_err();
            if failed {
                self.leg.close();
            }
            drop(permit);
            // The next slot becomes available only after the sink has flushed this record.
            let next = result.map(|()| {
                let (handoff, inbox) = oneshot::channel();
                self.inbox = inbox;
                handoff
            });
            if done.send(next).is_err() || failed {
                return;
            }
        }
    }
}

impl Drop for RecordWriter {
    fn drop(&mut self) {
        self.leg.close();
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "QUIC session closed")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use hbb_common::{
        base64::{engine::general_purpose::STANDARD, Engine as _},
        bytes::BytesMut,
        bytes_codec::BytesCodec,
        sodiumoxide::{self, crypto::secretbox::Key},
        tcp::{FramedStream, KxTranscript},
        tokio::{
            self,
            io::{AsyncReadExt, AsyncWriteExt},
            time::timeout,
        },
        tokio_util::codec::Encoder,
        transport_v1::{
            control::Trust,
            quic::{dial, QuicListener},
        },
    };
    use std::{cell::Cell, net::UdpSocket, time::Duration};

    const DEADLINE: Duration = Duration::from_secs(5);
    const BLOCKED: Duration = Duration::from_millis(100);
    const CLOSE_DEADLINE: Duration = Duration::from_millis(250);
    const LARGE: usize = 3 * 64 * 1024;

    pub(crate) struct Pair {
        _listener: QuicListener,
        pub(crate) client: Stream,
        pub(crate) peer: FramedStream,
        peer_leg: LegControl,
    }

    fn socket() -> UdpSocket {
        UdpSocket::bind("127.0.0.1:0").unwrap()
    }

    async fn pair() -> Pair {
        sodiumoxide::init().unwrap();
        let leaf = STANDARD.decode(LEAF).unwrap();
        let key = STANDARD.decode(LEAF_KEY).unwrap();
        let listener =
            QuicListener::bind(socket(), vec![leaf.into()], key.try_into().unwrap()).unwrap();
        let relay = listener.local_addr().unwrap();
        let client_socket = socket();
        let client_addr = client_socket.local_addr().unwrap();
        let (client, (peer, peer_leg)) = tokio::join!(
            async {
                let (control, mut duplex) = dial(
                    client_socket,
                    relay,
                    "localhost",
                    &Trust::ProvisionedPem(CA.to_vec()),
                    DEADLINE,
                )
                .await
                .unwrap();
                duplex.write_all(b"open").await.unwrap();
                Stream::from_quic(duplex, client_addr, control)
            },
            async {
                let initial = listener.next_incoming().await.unwrap();
                let initial = if initial.remote_address_validated() {
                    initial
                } else {
                    initial.retry().unwrap();
                    listener.next_incoming().await.unwrap()
                };
                let (control, mut duplex) = initial.accept(DEADLINE, DEADLINE).await.unwrap();
                let mut open = [0; 4];
                duplex.read_exact(&mut open).await.unwrap();
                assert_eq!(&open, b"open");
                (FramedStream::from(duplex, relay), control)
            },
        );
        Pair {
            _listener: listener,
            client,
            peer,
            peer_leg,
        }
    }

    fn secure(client: &mut Stream, peer: &mut FramedStream) {
        let t = KxTranscript {
            initiator_pk: &[1; 32],
            responder_pk: &[2; 32],
            advertised: 1,
            picked: 1,
        };
        client.set_negotiated_key(Key([3; 32]), true, &t).unwrap();
        peer.set_key_split(Key([3; 32]), false, &t).unwrap();
    }

    pub(crate) async fn secured_pair() -> Pair {
        let mut pair = pair().await;
        secure(&mut pair.client, &mut pair.peer);
        pair
    }

    fn append_peer_record(peer: &mut FramedStream, record: &[u8], wire: &mut BytesMut) {
        let ciphertext = peer.2.as_mut().unwrap().enc(record);
        BytesCodec::new().encode(ciphertext.into(), wire).unwrap();
    }

    fn offer(writer: &mut SessionWriter<Vec<u8>, u64>, work: Vec<u8>, fence: u64) {
        let permit = writer
            .budget()
            .try_reserve(RecordClass::Ordinary, work.capacity(), work.len())
            .unwrap();
        writer.offer(permit, work, fence).unwrap();
    }

    #[tokio::test]
    async fn recovery_controls_fit_inside_the_existing_control_budget() {
        timeout(DEADLINE, async {
            let pair = secured_pair().await;
            let budget = RecordBudget::for_files(&pair.client, true).unwrap();
            let regular_charge = (CONTROL_BYTES - 2 * RECOVERY_CONTROL_BYTES) / 6;
            let regular: Vec<_> = (0..6)
                .map(|_| {
                    budget
                        .try_reserve(RecordClass::Control, regular_charge, 0)
                        .unwrap()
                })
                .collect();
            assert!(matches!(
                budget.try_reserve(RecordClass::Control, 0, 0),
                Err(ReserveError::Full)
            ));
            let proof: Vec<_> = (0..2)
                .map(|_| {
                    budget
                        .try_reserve(RecordClass::Recovery, RECOVERY_CONTROL_BYTES, 0)
                        .unwrap()
                })
                .collect();
            assert!(matches!(
                budget.try_reserve(RecordClass::Recovery, 0, 0),
                Err(ReserveError::Full)
            ));
            drop((regular, proof));
            assert!(matches!(
                budget.try_reserve(
                    RecordClass::Control,
                    CONTROL_BYTES - 2 * RECOVERY_CONTROL_BYTES + 1,
                    0
                ),
                Err(ReserveError::TooLarge)
            ));
            assert!(matches!(
                budget.try_reserve(RecordClass::Recovery, 0, RECOVERY_CONTROL_BYTES),
                Err(ReserveError::TooLarge)
            ));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn promotion_keeps_partial_frame_and_both_cipher_directions() {
        timeout(DEADLINE, async {
            let Pair {
                _listener,
                mut client,
                mut peer,
                ..
            } = pair().await;
            assert!(RecordBudget::for_stream(&client).is_err());
            assert!(client.begin_quic_session_writer().is_err());
            secure(&mut client, &mut peer);
            let budget = RecordBudget::for_stream(&client).unwrap();
            let prelogin = b"client after login".to_vec();
            let permit = budget
                .try_reserve(RecordClass::Ordinary, prelogin.capacity(), prelogin.len())
                .unwrap();
            let mut other = pair().await;
            secure(&mut other.client, &mut other.peer);
            assert!(SessionWriter::<Vec<u8>, u64>::start_with_budget(
                &mut other.client,
                budget.clone()
            )
            .is_err());
            client.send_raw(b"client login".to_vec()).await.unwrap();
            assert_eq!(&peer.next().await.unwrap().unwrap()[..], b"client login");

            let payload = vec![0x75; 256];
            let mut wire = BytesMut::new();
            append_peer_record(&mut peer, b"peer login", &mut wire);
            let partial_end = wire.len() + 31;
            append_peer_record(&mut peer, &payload, &mut wire);
            append_peer_record(&mut peer, b"read ahead", &mut wire);
            peer.get_mut()
                .write_all(&wire[..partial_end])
                .await
                .unwrap();
            assert_eq!(&client.next().await.unwrap().unwrap()[..], b"peer login");
            assert!(timeout(BLOCKED, client.next()).await.is_err());

            let (mut session, writer) =
                SessionWriter::start_with_budget(&mut client, budget).unwrap();
            let network = tokio::spawn(writer.run());
            assert!(client.begin_quic_session_writer().is_err());
            peer.get_mut()
                .write_all(&wire[partial_end..])
                .await
                .unwrap();
            assert_eq!(&client.next().await.unwrap().unwrap()[..], &payload);
            assert_eq!(&client.next().await.unwrap().unwrap()[..], b"read ahead");

            offer(&mut session, b"discard before commit".to_vec(), 1);
            session.offer(permit, prelogin, 2).unwrap();
            assert_eq!(
                session
                    .commit_next(&mut client, |fence| *fence == 2, Ok)
                    .unwrap(),
                Commit::Started
            );
            assert_eq!(
                &peer.next().await.unwrap().unwrap()[..],
                b"client after login"
            );
            assert_eq!(session.write_done().await.unwrap(), 2);
            assert!(session.inbound_allowed());
            drop(client);
            network.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn blocked_record_survives_rebind_with_reverse_traffic_and_order() {
        timeout(DEADLINE, async {
            let Pair {
                _listener,
                mut client,
                mut peer,
                peer_leg,
            } = pair().await;
            secure(&mut client, &mut peer);
            let client_leg = client.quic_control().unwrap().clone();
            let (client_id, peer_id) = (client_leg.stable_id(), peer_leg.stable_id());
            let (mut session, writer) = SessionWriter::start(&mut client).unwrap();
            let network = tokio::spawn(writer.run());
            let large: Vec<_> = (0..LARGE).map(|byte| (byte % 251) as u8).collect();
            offer(&mut session, large.clone(), 1);
            assert_eq!(
                session.commit_next(&mut client, |_| true, Ok).unwrap(),
                Commit::Started
            );
            assert!(timeout(BLOCKED, session.write_done()).await.is_err());

            let budget = session.budget();
            assert!(matches!(
                budget.try_reserve(RecordClass::Ordinary, 8 * 1024 * 1024, 1),
                Err(ReserveError::Full)
            ));
            let mut held: Vec<_> = (0..63)
                .map(|_| budget.try_reserve(RecordClass::Ordinary, 1, 1).unwrap())
                .collect();
            assert!(matches!(
                budget.try_reserve(RecordClass::Ordinary, 1, 1),
                Err(ReserveError::Full)
            ));
            assert!(matches!(
                budget.try_reserve(RecordClass::Ordinary, 0, usize::MAX),
                Err(ReserveError::TooLarge)
            ));
            session.offer(held.pop().unwrap(), vec![7], 3).unwrap();
            let control = budget.try_reserve(RecordClass::Control, 12, 12).unwrap();
            session.offer(control, b"next record".to_vec(), 2).unwrap();
            assert_eq!(
                session.commit_next(&mut client, |_| true, Ok).unwrap(),
                Commit::Busy
            );

            peer.send_raw(b"reverse while blocked".to_vec())
                .await
                .unwrap();
            assert_eq!(
                &client.next().await.unwrap().unwrap()[..],
                b"reverse while blocked"
            );
            let replacement = socket();
            let new_addr = replacement.local_addr().unwrap();
            assert_ne!(peer_leg.remote_addr(), new_addr);
            client_leg.rebind(replacement).unwrap();

            let received = peer.next().await.unwrap().unwrap();
            assert!(received.as_ref() == large.as_slice());
            let buffers = &session.in_flight.as_ref().unwrap().buffers;
            assert_eq!(buffers.retained, LARGE);
            assert_eq!(buffers.plaintext, LARGE);
            assert_eq!(buffers.ciphertext, LARGE + MACBYTES);
            println!("loopback retained bytes: {buffers:?}");
            assert_eq!(session.write_done().await.unwrap(), 1);
            let released = budget.try_reserve(RecordClass::Ordinary, 1, 1).unwrap();
            drop((held, released));
            assert_eq!(
                session.commit_next(&mut client, |_| true, Ok).unwrap(),
                Commit::Started
            );
            assert_eq!(&peer.next().await.unwrap().unwrap()[..], b"next record");
            assert_eq!(session.write_done().await.unwrap(), 2);
            assert_eq!(
                session.commit_next(&mut client, |_| true, Ok).unwrap(),
                Commit::Started
            );
            assert_eq!(&peer.next().await.unwrap().unwrap()[..], &[7]);
            assert_eq!(session.write_done().await.unwrap(), 3);
            assert!(timeout(BLOCKED, peer.next()).await.is_err());
            assert_eq!(client_leg.stable_id(), client_id);
            assert_eq!(peer_leg.stable_id(), peer_id);
            assert_eq!(peer_leg.remote_addr(), new_addr);
            session.close();
            network.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn close_wakes_blocked_writer_and_fences_buffered_inbound() {
        timeout(DEADLINE, async {
            let Pair {
                _listener,
                mut client,
                mut peer,
                ..
            } = pair().await;
            secure(&mut client, &mut peer);
            let (mut session, writer) = SessionWriter::start(&mut client).unwrap();
            let network = tokio::spawn(writer.run());
            let budget = session.budget();
            offer(&mut session, vec![0x54; LARGE], 1);
            offer(&mut session, b"queued".to_vec(), 2);
            assert_eq!(
                session.commit_next(&mut client, |_| true, Ok).unwrap(),
                Commit::Started
            );
            assert!(timeout(BLOCKED, session.write_done()).await.is_err());
            assert_eq!(session.in_flight_fence(), Some(&1));
            session.discard_uncommitted(|fence| *fence != 2);

            let mut wire = BytesMut::new();
            append_peer_record(&mut peer, b"before close", &mut wire);
            append_peer_record(&mut peer, b"buffered side effect", &mut wire);
            peer.get_mut().write_all(&wire).await.unwrap();
            assert_eq!(&client.next().await.unwrap().unwrap()[..], b"before close");
            session.close();
            let record = client.next().await.unwrap().unwrap();
            assert_eq!(&record[..], b"buffered side effect");
            let mut effects = Vec::new();
            if session.inbound_allowed() {
                effects.push(record);
            }
            assert!(effects.is_empty());

            let result = timeout(CLOSE_DEADLINE, session.write_done()).await.unwrap();
            assert!(result.is_err());
            timeout(CLOSE_DEADLINE, network).await.unwrap().unwrap();
            assert_eq!(budget.0.ordinary.slots.available_permits(), 64);
            assert_eq!(budget.0.ordinary.bytes.available_permits(), 8 * 1024 * 1024);
            assert!(matches!(
                budget.try_reserve(RecordClass::Control, 0, 0),
                Err(ReserveError::Closed)
            ));

            let Pair {
                _listener,
                mut client,
                mut peer,
                ..
            } = pair().await;
            secure(&mut client, &mut peer);
            let (mut session, writer) = SessionWriter::start(&mut client).unwrap();
            let mut writer = Some(writer);
            let encoded = Cell::new(false);
            let budget = session.budget();
            offer(&mut session, b"close before publication".to_vec(), 1);
            let result = session.commit_next(
                &mut client,
                |_| {
                    if encoded.get() {
                        drop(writer.take());
                    }
                    true
                },
                |work| {
                    encoded.set(true);
                    Ok(work)
                },
            );
            let error = result.unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&ReserveError::Closed));
            assert_eq!(budget.0.ordinary.slots.available_permits(), 64);
            assert_eq!(budget.0.ordinary.bytes.available_permits(), 8 * 1024 * 1024);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn file_pump_waits_for_credit_confirmation_and_final_flush() {
        use crate::transport_v1::file_pump::{FilePump, FileReceipt};
        use base::{
            fs::{DataSource, JobType, TransferJob, FILE_BLOCK_SIZE},
            message_proto::{
                file_transfer_send_confirm_request, message, FileTransferSendConfirmRequest,
                Message,
            },
        };
        use hbb_common::protobuf::Message as _;

        struct Source(std::path::PathBuf);
        impl Drop for Source {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        timeout(DEADLINE, async {
            let Pair { _listener, mut client, mut peer, .. } = pair().await;
            secure(&mut client, &mut peer);
            let (mut session, writer) = SessionWriter::<Message, FileReceipt>::start(&mut client).unwrap();
            let network = tokio::spawn(writer.run());
            let budget = session.budget();
            let mut pump = FilePump::default();
            let path = Source(std::env::temp_dir().join(format!("rustdesk-{}.zip", uuid::Uuid::new_v4())));
            std::fs::write(&path.0, []).unwrap();
            let job = |id| TransferJob::new_read(id, JobType::Generic, String::new(),
                DataSource::FilePath(path.0.clone()), 0, false, true, true).unwrap();
            let mut jobs = vec![job(7), job(8)];
            let all = budget.try_reserve(RecordClass::Ordinary, 8 * 1024 * 1024, 1).unwrap();
            assert!(pump.next(&mut jobs, &budget).await.unwrap().is_none());
            let data = vec![19; FILE_BLOCK_SIZE + 17];
            std::fs::write(&path.0, &data).unwrap();
            drop(all);
            for expected in [7, 8] {
                let record = pump.next(&mut jobs, &budget).await.unwrap().unwrap();
                let message::Union::FileResponse(response) = record.message.union.as_ref().unwrap() else { panic!("expected file response") };
                assert_eq!((response.digest().id, response.digest().file_size), (expected, data.len() as u64));
                session.offer(record.permit, record.message, record.receipt).unwrap();
                session.commit_next(&mut client, |r| pump.current(r), |m| Ok(m.write_to_bytes()?)).unwrap();
                let wire = peer.next().await.unwrap().unwrap();
                assert!(matches!(Message::parse_from_bytes(&wire).unwrap().union, Some(message::Union::FileResponse(_))));
                let receipt = session.write_done().await.unwrap();
                assert!(pump.flushed(&receipt, &mut jobs).is_none());
            }
            assert!(pump.next(&mut jobs, &budget).await.unwrap().is_none());
            jobs[1].confirm(&FileTransferSendConfirmRequest {
                id: 8,
                union: Some(file_transfer_send_confirm_request::Union::OffsetBlk(FILE_BLOCK_SIZE as u32)),
                ..Default::default()
            }).await;
            // Only the 17-byte tail, EOF and completion should follow this resume.
            for index in 0..3 {
                let record = pump.next(&mut jobs, &budget).await.unwrap().unwrap();
                session.offer(record.permit, record.message, record.receipt).unwrap();
                session.commit_next(&mut client, |r| pump.current(r), |m| Ok(m.write_to_bytes()?)).unwrap();
                let incoming = Message::parse_from_bytes(&peer.next().await.unwrap().unwrap()).unwrap();
                let Some(message::Union::FileResponse(response)) = incoming.union else { panic!("expected file response") };
                match index {
                    0 => assert_eq!(response.block().data.as_ref(), &data[FILE_BLOCK_SIZE..]),
                    1 => assert!(response.has_block() && response.block().data.is_empty()),
                    _ => assert!(response.has_done() && response.done().id == 8),
                }
                assert!(pump.next(&mut jobs, &budget).await.unwrap().is_none());
                assert_eq!(jobs.len(), 2);
                let receipt = session.write_done().await.unwrap();
                assert_eq!(pump.flushed(&receipt, &mut jobs).is_some(), index == 2);
            }
            assert_eq!(jobs.len(), 1);
            jobs[0].set_file_skipped();
            let stale = pump.next(&mut jobs, &budget).await.unwrap().unwrap();
            assert!(matches!(stale.message.union.as_ref(), Some(message::Union::FileResponse(r)) if r.error().error == "skipped"));
            pump.cancel(7);
            jobs[0] = job(7);
            let fresh = pump.next(&mut jobs, &budget).await.unwrap().unwrap();
            assert!(pump.flushed(&stale.receipt, &mut jobs).is_none());
            assert!(pump.current(&fresh.receipt));
            assert_eq!(jobs.len(), 1);
            #[cfg(unix)]
            {
                pump.cancel(7);
                jobs = vec![job(9), job(10)];
                let file = std::fs::OpenOptions::new().write(true).open(&path.0).unwrap();
                file.set_modified(std::time::UNIX_EPOCH - Duration::from_secs(60)).unwrap();
                let failed = pump.next(&mut jobs, &budget).await.unwrap().unwrap();
                session.offer(failed.permit, failed.message, failed.receipt).unwrap();
                session.commit_next(&mut client, |r| pump.current(r), |m| Ok(m.write_to_bytes()?)).unwrap();
                let error = Message::parse_from_bytes(&peer.next().await.unwrap().unwrap()).unwrap();
                assert!(matches!(error.union, Some(message::Union::FileResponse(r)) if r.has_error() && r.error().id == 9));
                let receipt = session.write_done().await.unwrap();
                assert!(pump.flushed(&receipt, &mut jobs).is_some());
                file.set_modified(std::time::SystemTime::now()).unwrap();
                let next = pump.next(&mut jobs, &budget).await.unwrap().unwrap();
                assert!(matches!(next.message.union, Some(message::Union::FileResponse(r)) if r.has_digest() && r.digest().id == 10));
            }
            session.close();
            network.await.unwrap();
        })
        .await
        .unwrap();
    }

    // The adapter’s localhost test identity, valid through 2120.
    const CA: &[u8] = br#"-----BEGIN CERTIFICATE-----
MIIBfDCCASGgAwIBAgIBATAKBggqhkjOPQQDAjAkMSIwIAYDVQQDDBlUcmFuc3Bv
cnQgVjEgUVVJQyB0ZXN0IENBMCAXDTIwMDEwMTAwMDAwMFoYDzIxMjAwMTAxMDAw
MDAwWjAkMSIwIAYDVQQDDBlUcmFuc3BvcnQgVjEgUVVJQyB0ZXN0IENBMFkwEwYH
KoZIzj0CAQYIKoZIzj0DAQcDQgAEwMcbQGCCm2T3SQcIJubpUdYvqghpNbFB5WdG
kztPoZWk8sKk0EOSDckWnGcPWdlXguU2AdCgQqmv2NMeGBL9qaNCMEAwDwYDVR0T
AQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwHQYDVR0OBBYEFGrjJ115MD/SZS3o
fZE+MmLDotzbMAoGCCqGSM49BAMCA0kAMEYCIQCJR5fvMC3Px3CwhNd7rgPSiYhH
T6u5/r/HOa+YoJLwJQIhANo137dVIBrdLj8sk+gQuqYCgTCkuNJwTi5ZbMCLEZhJ
-----END CERTIFICATE-----
"#;
    const LEAF: &str = concat!(
        "MIIBtjCCAVygAwIBAgIBAjAKBggqhkjOPQQDAjAkMSIwIAYDVQQDDBlUcmFuc3Bv",
        "cnQgVjEgUVVJQyB0ZXN0IENBMCAXDTIwMDEwMTAwMDAwMFoYDzIxMjAwMTAxMDAw",
        "MDAwWjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjOPQMB",
        "BwNCAAS0B9xbIGJxpwouJKvctrqWhPNpasOYlVG0o6gT6cuqtEvnwpmL8KwiI2n/",
        "UQsgMNO4ZzcUHgjM/c6ZbwHYBafxo4GMMIGJMAwGA1UdEwEB/wQCMAAwDgYDVR0P",
        "AQH/BAQDAgeAMBMGA1UdJQQMMAoGCCsGAQUFBwMBMBQGA1UdEQQNMAuCCWxvY2Fs",
        "aG9zdDAdBgNVHQ4EFgQUyQLQn7r49wZYOD1CYrP/X7732E0wHwYDVR0jBBgwFoAU",
        "auMnXXkwP9JlLeh9kT4yYsOi3NswCgYIKoZIzj0EAwIDSAAwRQIgeilVmJFtVF9X",
        "VD5la1Qu5+RNOVAEuCk3K4aAnHbrIwMCIQDi/e867+mnQPgzbldHS1cskWuRb508",
        "Axy1u4++sNvSTQ==",
    );
    const LEAF_KEY: &str = concat!(
        "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg7hfimpzu0bPq2hfb",
        "IbdewE2ACCBtehQBs7bIt7j7p9ihRANCAAS0B9xbIGJxpwouJKvctrqWhPNpasOY",
        "lVG0o6gT6cuqtEvnwpmL8KwiI2n/UQsgMNO4ZzcUHgjM/c6ZbwHYBafx",
    );
}
