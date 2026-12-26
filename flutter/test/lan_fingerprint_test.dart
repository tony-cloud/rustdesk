import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _Binding extends Fake implements RustdeskImpl {
  final replies = <(UuidValue, String, String)>[];

  @override
  Future<void> sessionSetCommon(
      {required UuidValue sessionId,
      required String key,
      required String value,
      dynamic hint}) async {
    replies.add((sessionId, key, value));
  }

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';

  @override
  String translate({required String name, required String locale, dynamic hint}) =>
      name;
}

class _Session extends Fake implements FFI {
  @override
  final sessionId = Uuid().v4obj();
  @override
  final dialogManager = OverlayDialogManager();
  @override
  bool get closed => false;
}

void main() {
  testWidgets('LAN trust requires an explicit answer for the displayed host',
      (tester) async {
    final binding = _Binding();
    platformFFI.setBindingForTesting(binding);
    final session = _Session();
    final id = session.sessionId;
    final listener = FfiModel(WeakReference(session))
        .startEventListener(id, 'lan:192.168.1.2:21120');
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));

    Future<void> prompt(String request, {bool changed = false}) async {
      await listener({
        'name': 'lan_fingerprint',
        'request': request,
        'endpoint': '192.168.1.2:21120',
        'id': '123456789',
        'fingerprint': 'aa bb cc dd',
        'changed': changed,
      });
      await tester.pumpAndSettle();
    }

    await prompt('first');
    expect(find.text('Trust this host?'), findsOneWidget);
    expect(
        find.textContaining(
            '192.168.1.2:21120\nID: 123456789\nFingerprint: aa bb cc dd'),
        findsOneWidget);
    expect(binding.replies, isEmpty);
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pumpAndSettle();
    expect(binding.replies.single, (id, 'lan-fingerprint', 'first:N'));

    await prompt('expired');
    await listener({'name': 'cancel_msgbox', 'tag': 'expired'});
    await tester.pumpAndSettle();
    expect(binding.replies.last, (id, 'lan-fingerprint', 'expired:N'));

    await prompt('new');
    await listener({'name': 'cancel_msgbox', 'tag': 'expired'});
    await tester.pumpAndSettle();
    await tester.tap(find.text('Trust and connect'));
    await tester.pumpAndSettle();
    expect(binding.replies.last, (id, 'lan-fingerprint', 'new:Y'));

    await prompt('changed', changed: true);
    expect(find.text('Host fingerprint changed'), findsOneWidget);
    expect(find.text('Trust and connect'), findsNothing);
    await tester.tap(find.text('Forget fingerprint'));
    await tester.pumpAndSettle();
    expect(binding.replies.last, (id, 'lan-fingerprint', 'changed:Y'));
  });
}
