use super::{invalid, validate_snapshot};
use std::{io, time::Duration};
use tokio::time::timeout;
use usb_tunnel_proto::{
    read_command, read_reply, write_urb, BoxStream, DescriptorSnapshot, Pending, TunnelStream, Urb,
    CMD_SUBMIT, CMD_UNLINK, DIR_IN, DIR_OUT,
};

const DEVICE: [u8; 8] = [0x80, 6, 0, 1, 0, 0, 18, 0];
const CONFIGURATION: [u8; 8] = [0x80, 8, 0, 0, 0, 0, 1, 0];
const STALL: i32 = -32;

fn select(value: u8) -> [u8; 8] {
    [0, 9, value, 0, 0, 0, 0, 0]
}

// Only one physical request can be outstanding. Its entire header, including
// the sequence number and transfer flags, is independent of the guest URB.
async fn physical(stream: &mut BoxStream, devid: u32, setup: [u8; 8]) -> io::Result<Vec<u8>> {
    let request = Urb {
        command: CMD_SUBMIT,
        seqnum: 1,
        devid,
        direction: u32::from(setup[0] >> 7),
        length: u32::from(setup[6]),
        setup,
        ..Default::default()
    };
    timeout(Duration::from_secs(2), async {
        write_urb(stream, &request).await?;
        let reply = read_reply(stream, |seq| {
            (seq == request.seqnum).then(|| Pending::from(&request))
        })
        .await?;
        if reply.status != 0 || reply.length != request.length {
            return Err(invalid("physical USB control transfer failed"));
        }
        Ok(reply.data)
    })
    .await?
}

pub(super) struct Gate {
    stream: Option<BoxStream>,
    devid: u32,
    descriptor: Vec<u8>,
    configuration: u8,
    pub(super) reads: u64,
    pub(super) denied_controls: u64,
    pub(super) denied_writes: u64,
}

impl Gate {
    pub(super) async fn prepare(
        snapshot: &mut DescriptorSnapshot,
        mut stream: Option<BoxStream>,
    ) -> io::Result<Self> {
        let configuration = validate_snapshot(snapshot)?;
        let devid = snapshot.devid;
        let device = snapshot
            .descriptors
            .iter_mut()
            .find(|d| d.kind == 1)
            .ok_or_else(|| invalid("missing device descriptor"))?;
        if let Some(driver) = &mut stream {
            if physical(driver, devid, DEVICE).await? != device.data {
                return Err(invalid("physical USB device descriptor mismatch"));
            }
            let mut current = physical(driver, devid, CONFIGURATION).await?;
            if current == [0] {
                // Only local setup may select the sole validated configuration.
                physical(driver, devid, select(configuration)).await?;
                current = physical(driver, devid, CONFIGURATION).await?;
            }
            if current != [configuration] {
                return Err(invalid("unexpected physical USB configuration"));
            }
        }
        // Linux logs USB strings during enumeration. Use the same redacted
        // descriptor in the initial snapshot and in subsequent EP0 replies.
        device.data[14..17].fill(0);
        let descriptor = device.data.clone();
        snapshot.descriptors.retain(|d| d.kind != 3);
        Ok(Self {
            stream,
            devid,
            descriptor,
            configuration,
            reads: 0,
            denied_controls: 0,
            denied_writes: 0,
        })
    }

    pub(super) async fn serve(&mut self, mut local: impl TunnelStream) -> io::Result<()> {
        loop {
            let request = read_command(&mut local).await?;
            if request.devid != self.devid {
                return Err(invalid("incorrect USB device route"));
            }
            let reply = match (
                request.command,
                request.ep,
                request.direction,
                request.setup,
            ) {
                // Serialized processing means the targeted submit has completed.
                (CMD_UNLINK, ..) => request.completion(0, vec![]),
                (CMD_SUBMIT, 0, DIR_IN, CONFIGURATION) => {
                    if let Some(driver) = &mut self.stream {
                        if physical(driver, self.devid, CONFIGURATION).await?
                            != [self.configuration]
                        {
                            return Err(invalid("physical USB configuration changed"));
                        }
                    }
                    self.reads += 1;
                    request.completion(0, vec![self.configuration])
                }
                (CMD_SUBMIT, 0, DIR_IN, DEVICE) => request.completion(0, self.descriptor.clone()),
                (CMD_SUBMIT, 0, DIR_OUT, setup) if setup == select(self.configuration) => {
                    request.completion(0, vec![])
                }
                _ => {
                    self.denied_controls += u64::from(request.ep == 0);
                    self.denied_writes += u64::from(request.direction == DIR_OUT);
                    request.completion(STALL, vec![])
                }
            };
            write_urb(&mut local, &reply).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};

    async fn prepared() -> (Gate, DuplexStream) {
        let mut snapshot = crate::synthetic();
        snapshot.descriptors[0].data[14..17].copy_from_slice(&[1, 2, 3]);
        snapshot.descriptors.push(usb_tunnel_proto::Descriptor {
            kind: 3,
            index: 3,
            w_index: 0x0409,
            data: vec![4, 3, b'X', 0],
        });
        let original = snapshot.get(1, 0, 0).unwrap().to_vec();
        let (stream, mut driver) = duplex(512);
        let setup = async {
            for (setup, data) in [(DEVICE, original), (CONFIGURATION, vec![1])] {
                let request = read_command(&mut driver).await.unwrap();
                assert_eq!(request.setup, setup);
                write_urb(&mut driver, &request.completion(0, data))
                    .await
                    .unwrap();
            }
        };
        let (result, ()) =
            tokio::join!(Gate::prepare(&mut snapshot, Some(Box::new(stream))), setup);
        assert_eq!(snapshot, crate::synthetic());
        (result.unwrap(), driver)
    }

    fn command(setup: [u8; 8]) -> Urb {
        Urb {
            command: CMD_SUBMIT,
            seqnum: 77,
            devid: crate::synthetic().devid,
            direction: u32::from(setup[0] >> 7),
            length: u32::from(setup[6]),
            setup,
            ..Default::default()
        }
    }

    async fn submit(peer: &mut DuplexStream, request: Urb) -> Urb {
        write_urb(peer, &request).await.unwrap();
        read_reply(peer, |_| Some(Pending::from(&request)))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn only_canonical_get_configuration_reaches_the_device() {
        let (mut gate, mut driver) = prepared().await;
        let (local, mut peer) = duplex(512);
        let guest = async {
            let device = submit(&mut peer, command(DEVICE)).await;
            assert_eq!(device.data, crate::synthetic().get(1, 0, 0).unwrap());
            assert_eq!(submit(&mut peer, command(select(1))).await.status, 0);
            let read = Urb {
                transfer_flags: u32::MAX,
                interval: 83,
                start_frame: 29,
                ..command(CONFIGURATION)
            };
            let reply = submit(&mut peer, read).await;
            assert_eq!((reply.seqnum, reply.status, reply.data), (77, 0, vec![1]));
        };
        let hardware = async {
            let read = read_command(&mut driver).await.unwrap();
            assert_eq!(
                read,
                Urb {
                    seqnum: 1,
                    ..command(CONFIGURATION)
                }
            );
            write_urb(&mut driver, &read.completion(0, vec![1]))
                .await
                .unwrap();
        };
        tokio::select! {
            result = gate.serve(local) => panic!("gate stopped early: {result:?}"),
            _ = async { tokio::join!(guest, hardware) } => (),
        }
        drop(gate);
        assert_eq!(driver.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn line_control_data_and_malformed_requests_never_reach_hardware() {
        let (mut gate, mut driver) = prepared().await;
        let (local, mut peer) = duplex(512);
        let guest = async {
            for state in 0..=3 {
                let req = command([0x21, 0x22, state, 0, 0, 0, 0, 0]);
                assert_eq!(submit(&mut peer, req).await.status, STALL);
            }
            for request in [
                command([0x21, 0x23, 1, 0, 0, 0, 0, 0]),
                Urb {
                    data: vec![0; 7],
                    ..command([0x21, 0x20, 0, 0, 0, 0, 7, 0])
                },
                command([0xa1, 0x21, 0, 0, 0, 0, 7, 0]),
                command([0x40, 9, 1, 0, 0, 0, 0, 0]),
                command([0xc0, 8, 0, 0, 0, 0, 1, 0]),
                command([0x80, 8, 0, 0, 1, 0, 1, 0]),
                command([0x80, 6, 3, 3, 9, 4, 4, 0]),
                command(select(0)),
                command(select(2)),
                Urb {
                    ep: 2,
                    ..command(CONFIGURATION)
                },
                Urb {
                    ep: 2,
                    length: 1,
                    data: vec![7],
                    ..command([0; 8])
                },
            ] {
                assert_eq!(submit(&mut peer, request).await.status, STALL);
            }
            let unlink = Urb {
                command: CMD_UNLINK,
                unlink_seqnum: 12,
                ..command([0; 8])
            };
            assert_eq!(submit(&mut peer, unlink).await.status, 0);

            let mut malformed = [0; 48];
            malformed[3] = CMD_SUBMIT as u8;
            malformed[8..12].copy_from_slice(&crate::synthetic().devid.to_be_bytes());
            malformed[15] = DIR_IN as u8;
            malformed[40..].copy_from_slice(&CONFIGURATION);
            peer.write_all(&malformed).await.unwrap();
        };
        let (result, ()) = tokio::join!(gate.serve(local), guest);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        drop(gate);
        assert_eq!(driver.read(&mut [0]).await.unwrap(), 0);
    }
}
