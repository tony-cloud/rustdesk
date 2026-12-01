import { compressedVideoLimit, ExtraVideoWorker } from './software_decode';

test('the extra decoder drops a saturated queue once and fails a single oversized access unit', async () => {
  const refresh = jest.fn();
  const failure = jest.fn();
  const display = new ExtraVideoWorker().create(0, 'h264s', jest.fn(), refresh, failure);
  const backing = new Uint8Array(compressedVideoLimit + 1);
  const data = backing.subarray(1, compressedVideoLimit / 4 + 1);
  const delta = { data, key: false, pts: 0n };
  display.push([{ ...delta, key: true }, ...Array(4).fill(delta)]);
  await new Promise<void>((resolve) => setImmediate(resolve));
  expect(refresh).toHaveBeenCalledTimes(1);
  expect(failure).not.toHaveBeenCalled();
  display.push([delta]);
  await new Promise<void>((resolve) => setImmediate(resolve));
  expect(refresh).toHaveBeenCalledTimes(1);
  display.push([{ data: backing, key: true, pts: 0n }]);
  expect(failure).toHaveBeenCalledWith('A software video access unit exceeds the 8 MiB limit');
  display.close();
});

test.each([
  ['', 'The software video worker failed'],
  ['Decoder rejected the packet', 'Decoder rejected the packet'],
])('the extra decoder reports failure details once when the worker message is %j', (message, expected) => {
  const failure = jest.fn();
  const display = new ExtraVideoWorker().create(0, 'h264s', jest.fn(), jest.fn(), failure);
  display.failed(new Error(message));
  display.failed(new Error(message));
  expect(failure.mock.calls).toEqual([[expected]]);
});
