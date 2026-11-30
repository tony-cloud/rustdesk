import { BrowserInput } from './input';

test('Flutter’s default mouse event moves the pointer to absolute coordinates', () => {
  const browser = {
    addEventListener: jest.fn(),
    document: { addEventListener: jest.fn() },
  } as unknown as Window;
  const send = jest.fn();
  const input = new BrowserInput(browser, send, () => false, () => false);
  try {
    input.allow(true);
    input.mouse({ type: '', x: '76', y: '45' });
    expect(send).toHaveBeenCalledWith({
      $case: 'mouse_event', value: { mask: 0, x: 76, y: 45, modifiers: [] },
    });
  } finally {
    input.close();
  }
});
