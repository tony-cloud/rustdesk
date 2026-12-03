import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _Binding extends Fake implements RustdeskImpl {
  int reconnects = 0;

  @override
  Future<void> sessionReconnect(
      {required UuidValue sessionId, required bool forceRelay, dynamic hint}) async {
    reconnects++;
  }

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';

  @override
  String translate({required String name, required String locale, dynamic hint}) =>
      name;
}

class _Input extends Fake implements InputModel {
  @override
  bool setRelativeMouseMode(bool enabled) => true;
}

class _Session extends Fake implements FFI {
  @override
  final sessionId = UuidValue('00000000-0000-0000-0000-000000000000');
  @override
  final inputModel = _Input();
  @override
  final dialogManager = OverlayDialogManager();
  @override
  bool get closed => false;
  @override
  late final ffiModel = FfiModel(WeakReference(this));
}

void main() {
  testWidgets('terminal V1 setup error cancels pending automatic reconnects',
      (tester) async {
    final binding = _Binding();
    platformFFI.setBindingForTesting(binding);
    final session = _Session();
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));

    final listener = session.ffiModel.startEventListener(session.sessionId, '100');
    Future<void> message(String type, String title, String text,
            {bool retry = false}) =>
        listener({
          'name': 'msgbox',
          'type': type,
          'title': title,
          'text': text,
          'link': '',
          'hasRetry': '$retry',
        });

    await message('restarting', 'Restarting remote device', 'Please wait.');
    await message('error', 'Connection Error', 'The connection closed.', retry: true);
    expect(binding.reconnects, 1);

    const failure = 'Could not confirm Transport V1 Commit';
    await message('transport-v1-terminal-error', 'Error', failure);
    await tester.pump(const Duration(seconds: 8));

    expect(binding.reconnects, 1);
    expect(find.text(failure), findsOneWidget);
    session.dialogManager.dismissAll();
    await tester.pumpAndSettle();
  });
}
