import { cryptoReady, SessionCipher, splitSessionKeys } from './crypto';
import { Message } from './generated/message';
import { RendezvousMessage } from './generated/rendezvous';

const bytes = (hex: string) => new Uint8Array(Buffer.from(hex, 'hex'));

test('RustDesk cursor IDs survive the protobuf and decimal JS boundary', () => {
  const wire = bytes('70ffffffffffffffffff01');
  const message = Message.decode(wire);
  expect(message.union).toEqual({ $case: 'cursor_id', value: 18446744073709551615n });
  expect(Message.encode(message).finish()).toEqual(wire);
});

test('current rendezvous key exchange type carries version and signature', () => {
  const wire = bytes('ca01090a010110011a020203');
  const message = RendezvousMessage.decode(wire);
  expect(message.union).toEqual({
    $case: 'key_exchange',
    value: { keys: [bytes('01')], version: 1, signed_params: bytes('0203') },
  });
  expect(RendezvousMessage.encode(message).finish()).toEqual(wire);
});

test('legacy frames and versioned subkeys match hbb_common tcp.rs wire vectors', async () => {
  await cryptoReady();
  const key = new Uint8Array(32).fill(0x11);
  const message = new TextEncoder().encode('hello');
  const legacy = new SessionCipher(key.slice());
  const legacyFrame = legacy.seal(message);
  expect(legacyFrame).toEqual(bytes('3b768f827fdcc4af555b9e42533be6611e2c333481'));
  expect(legacy.open(legacyFrame)).toEqual(message);

  const transcript = {
    initiatorKey: new Uint8Array(32).fill(0x22),
    responderKey: new Uint8Array(32).fill(0x33),
    advertised: 1,
    selected: 1,
  };
  const { initiator, responder } = splitSessionKeys(key, transcript);
  expect(initiator).toEqual(bytes('c189ec6e1935c0751cfc85a0f075405cae507d7925bb19687caf56cbb54e0ecf'));
  expect(responder).toEqual(bytes('8a62648e9195cb10ea900c0a24d2a166c1e982347a2dc6833c3e756bf5715d36'));
  expect(splitSessionKeys(key, { ...transcript, advertised: 3 })).toEqual({
    initiator: bytes('25b0778ae600f9731c7fa457d1cc5d40071b0aa3d34c90b53e1d5344b0e7123a'),
    responder: bytes('5bbde0ac6a708d4cd1ff807125d79cb6030bde62f7a66b6cc1a79e31bd657756'),
  });
});
