import { type HardwareKvmInput, KvmStatus, KvmStatus_Capture, KvmStatus_Input, type Message, MouseEvent, OptionMessage } from './generated/message';

export const hardwareKvmVersion = 1;

export function hardwareKvmRequest(loginMethod: string): { version: number; request_input: boolean } | undefined {
  if (loginMethod === 'hardware-kvm-view' || loginMethod === 'hardware-kvm-control') {
    return { version: hardwareKvmVersion, request_input: loginMethod === 'hardware-kvm-control' };
  }
}

export class HardwareKvmGate {
  private status?: KvmStatus;
  private decoded = false;
  private presented = false;
  private attempt = 0;

  constructor(private requestedInput: boolean) {}

  get round(): string { return this.attempt.toString(); }

  begin(): void {
    this.clear();
    ++this.attempt;
  }

  update(status: KvmStatus): void {
    if (status.version !== hardwareKvmVersion || !status.target || new TextEncoder().encode(status.target).length > 128 ||
      /[\u0000-\u001f\u007f-\u009f]/.test(status.target) || status.capture < 0 || status.capture > 5 ||
      status.input < 0 || status.input > 7 || (this.status && this.status.target !== status.target)) {
      throw new Error('The remote computer did not confirm the requested hardware KVM target');
    }
    this.status = status;
    if (!this.mayRender()) {
      this.decoded = false;
      this.presented = false;
    }
  }

  retire(): KvmStatus | undefined {
    if (!this.status || !this.mayRender()) return;
    const status = { ...this.status, capture: KvmStatus_Capture.Offline, input: KvmStatus_Input.Unavailable };
    this.update(status);
    return status;
  }

  mayRender(): boolean {
    const capture = this.status?.capture;
    return capture === KvmStatus_Capture.Streaming || capture === KvmStatus_Capture.SignalLocked;
  }

  frameDecoded(): void {
    if (this.mayRender()) this.decoded = true;
  }

  firstFramePresented(round: unknown, receipt: unknown): void {
    if (round === this.round && numberFrom(receipt, 1, 0xffffffff) !== undefined && this.decoded && this.mayRender()) {
      this.presented = true;
    }
  }

  allowsInput(): boolean {
    return this.requestedInput && this.presented && this.mayRender() && this.status?.input === KvmStatus_Input.Controlling;
  }

  clear(): void {
    this.status = undefined;
    this.decoded = false;
    this.presented = false;
  }
}

function numberFrom(value: unknown, minimum: number, maximum: number): number | undefined {
  if (typeof value !== 'string' || !/^-?\d{1,10}$/.test(value)) return;
  const number = Number(value);
  if (number >= minimum && number <= maximum) return number;
}

export function hardwareKvmInput(payload: Record<string, unknown>): HardwareKvmInput | undefined {
  switch (payload.hardware_kvm) {
    case 'release_all': return { union: { $case: 'release_all', value: true } };
    case 'key': {
      const usage = numberFrom(payload.usage, 0x70004, 0x700e7);
      if (usage === undefined || (payload.down !== '0' && payload.down !== '1')) return;
      return { union: { $case: 'key', value: { usage, down: payload.down === '1' } } };
    }
    case 'mouse': {
      const mask = numberFrom(payload.mask, 0, 39);
      const x = numberFrom(payload.x, -0x80000000, 0x7fffffff);
      const y = numberFrom(payload.y, -0x80000000, 0x7fffffff);
      if (mask === undefined || x === undefined || y === undefined) return;
      const type = mask & 7;
      const button = mask >> 3;
      if (!(type === 1 || type === 2 ? [1, 2, 4].includes(button) : [0, 3, 5].includes(type) && button === 0)) return;
      return { union: { $case: 'mouse', value: MouseEvent.fromPartial({ mask, x, y }) } };
    }
  }
}

type SessionCommand = NonNullable<Message['union']>;

export function kvmCommand(command: SessionCommand, gate: HardwareKvmGate): SessionCommand | undefined {
  if (!gate.mayRender()) return;
  if (command.$case === 'hardware_kvm_input') return gate.allowsInput() ? command : undefined;
  if (command.$case !== 'misc') return;
  const misc = command.value.union;
  if (!misc) return;
  if (misc.$case === 'refresh_video' || (misc.$case === 'refresh_video_display' && misc.value === 0)) return command;
  if (misc.$case !== 'option') return;
  const { image_quality, custom_image_quality, custom_fps, supported_decoding } = misc.value;
  return { $case: 'misc', value: { union: { $case: 'option', value: OptionMessage.fromPartial({
    image_quality, custom_image_quality, custom_fps, supported_decoding,
  }) } } };
}
