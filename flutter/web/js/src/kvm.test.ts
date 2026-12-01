import { KvmStatus, KvmStatus_Capture, KvmStatus_Input } from './generated/message';
import { HardwareKvmGate, hardwareKvmInput } from './kvm';

const active = KvmStatus.fromPartial({
  version: 1, target: 'console', capture: KvmStatus_Capture.Streaming, input: KvmStatus_Input.Controlling,
});

test('hardware KVM control waits for this round’s decoded and painted frame and live lease', () => {
  const gate = new HardwareKvmGate(true);
  gate.begin();
  gate.update(active);
  gate.firstFramePresented('1', '1');
  expect(gate.allowsInput()).toBe(false);
  gate.frameDecoded();
  gate.firstFramePresented('1', '1');
  expect(gate.allowsInput()).toBe(true);
  gate.update({ ...active, capture: KvmStatus_Capture.SignalLost });
  expect(gate.allowsInput()).toBe(false);

  gate.begin();
  gate.update(active);
  gate.frameDecoded();
  gate.firstFramePresented('1', '1');
  expect(gate.allowsInput()).toBe(false);
  gate.firstFramePresented('2', '1');
  expect(gate.allowsInput()).toBe(true);
  gate.update({ ...active, input: KvmStatus_Input.ViewOnly });
  expect(gate.allowsInput()).toBe(false);
  expect(gate.retire()).toMatchObject({ target: 'console', capture: KvmStatus_Capture.Offline });
  expect(gate.mayRender()).toBe(false);
});

test('hardware KVM accepts typed input with a full HID usage', () => {
  expect(hardwareKvmInput({ hardware_kvm: 'key', usage: '458756', down: '1' })?.union)
    .toEqual({ $case: 'key', value: { usage: 0x70004, down: true } });
  expect(hardwareKvmInput({ hardware_kvm: 'key', usage: '4', down: '1' })).toBeUndefined();
  expect(hardwareKvmInput({ hardware_kvm: 'mouse', mask: '35', x: '1', y: '10' })).toBeUndefined();
});
