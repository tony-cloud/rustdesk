import sodium from 'libsodium-wrappers';
import { decompress } from './compression';
import type { Message, TerminalAction, TerminalResponse } from './generated/message';
import { text } from './settings';

type Dispatch = (message: NonNullable<Message['union']>) => void;
type Emit = (name: string, content: Record<string, unknown>) => void;
const maxTerminalBytes = 4 * 1024 * 1024;

function validId(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value >= 0 && value <= 0x7fffffff;
}

function validDimension(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && value > 0 && value <= 0xffff;
}

export class BrowserTerminal {
  private readonly pending = new Set<number>();
  private readonly opened = new Set<number>();

  constructor(private send: Dispatch, private emit: Emit, private setServiceId: (value: string) => void) {}

  command(action: string, payload: Record<string, unknown>): void {
    const terminal_id = payload.terminal_id;
    if (!validId(terminal_id)) throw new Error('Invalid terminal ID');
    const { rows, cols } = payload;
    let union: TerminalAction['union'];
    switch (action) {
      case 'open_terminal':
        if (!validDimension(rows) || !validDimension(cols)) throw new Error('Invalid terminal size');
        if (this.pending.has(terminal_id) || this.opened.has(terminal_id)) return;
        union = { $case: 'open', value: { terminal_id, rows, cols } };
        this.pending.add(terminal_id);
        break;
      case 'resize_terminal':
        if (!validDimension(rows) || !validDimension(cols)) throw new Error('Invalid terminal size');
        if (!this.opened.has(terminal_id) && !this.pending.has(terminal_id)) return;
        union = { $case: 'resize', value: { terminal_id, rows, cols } };
        break;
      case 'send_terminal_input': {
        if (!this.opened.has(terminal_id)) return;
        const data = new TextEncoder().encode(text(payload.data));
        if (data.length) union = { $case: 'data', value: { terminal_id, data, compressed: false } };
        break;
      }
      case 'close_terminal':
        if (!this.opened.has(terminal_id) && !this.pending.has(terminal_id)) return;
        this.pending.delete(terminal_id);
        this.opened.delete(terminal_id);
        union = { $case: 'close', value: { terminal_id } };
        break;
    }
    if (union) this.send({ $case: 'terminal_action', value: { union } });
  }

  receive(response: TerminalResponse): void {
    const outcome = response.union;
    if (!outcome) return;
    const { terminal_id } = outcome.value;
    switch (outcome.$case) {
      case 'opened':
        if (!this.pending.delete(terminal_id)) return;
        if (outcome.value.success) {
          this.opened.add(terminal_id);
          if (outcome.value.service_id) this.setServiceId(outcome.value.service_id);
        }
        this.emit('terminal_response', { type: 'opened', ...outcome.value });
        break;
      case 'data': {
        if (!this.opened.has(terminal_id)) return;
        const { data, compressed } = outcome.value;
        try {
          if (data.length > maxTerminalBytes) throw new Error('Terminal output packet is too large');
          const bytes = compressed ? decompress(data, maxTerminalBytes) : data;
          this.emit('terminal_response', { type: 'data', terminal_id, data: sodium.to_base64(bytes, sodium.base64_variants.ORIGINAL) });
        } catch {
          this.emit('terminal_response', { type: 'error', terminal_id, message: 'Could not read terminal output' });
        }
        break;
      }
      case 'closed':
      case 'error':
        if (!this.opened.delete(terminal_id) && !this.pending.delete(terminal_id)) return;
        this.emit('terminal_response', { type: outcome.$case, ...outcome.value });
        break;
    }
  }

  clear(): void {
    this.opened.clear();
    this.pending.clear();
  }
}
