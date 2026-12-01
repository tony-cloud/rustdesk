import 'dart:async';

import 'package:flutter_hbb/models/web_video_frame_queue.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('A retired video import cannot replace the new connection image',
      () async {
    final oldImportStarted = Completer<void>();
    final oldImage = Completer<String>();
    final delivered = Completer<String>();
    final discarded = <String>[];
    final queue = WebVideoFrameQueue<String, String>(
      importFrame: (frame) async {
        if (frame != 'old') return frame;
        oldImportStarted.complete();
        return await oldImage.future;
      },
      closeFrame: (_) {},
      disposeImage: discarded.add,
      onImportError: (error, _) => fail('Frame import failed: $error'),
      onCallbackError: (error, _) => fail('Frame callback failed: $error'),
    );
    queue.beginSession((_, image, isCurrent) async {
      if (isCurrent()) delivered.complete(image);
    });

    queue.submit(0, 'old');
    await oldImportStarted.future;
    queue.retirePendingFrames();
    queue.submit(0, 'new');
    oldImage.complete('old');

    expect(await delivered.future, 'new');
    expect(discarded, ['old']);
  });
}
