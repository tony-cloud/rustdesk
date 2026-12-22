import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/dialog.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  String destination = '';
  bool? remember;
  int resets = 0;
  bool? synced;

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';

  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';

  @override
  bool isDisableAb({dynamic hint}) => false;

  @override
  bool isDisableAccount({dynamic hint}) => false;

  @override
  bool isDisableGroupPanel({dynamic hint}) => false;

  @override
  String? sessionGetCommonSync(
          {required SessionID sessionId,
          required String key,
          required String param,
          dynamic hint}) =>
      key == 'remember-destination' ? destination : '';

  @override
  Future<bool?> sessionGetRemember(
          {required SessionID sessionId, dynamic hint}) async =>
      remember ?? true;

  @override
  Future<void> sessionLogin(
      {required SessionID sessionId,
      required String osUsername,
      required String osPassword,
      required String password,
      required bool remember,
      dynamic hint}) async {
    this.remember = remember;
  }

  @override
  Future<bool> mainClearRememberedConnections({dynamic hint}) async {
    resets++;
    return synced ?? (throw StateError('No acknowledgment'));
  }
}

void main() {
  final binding = _Binding();
  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(binding);
    await initGlobalFFI();
  });

  Future<void> start(WidgetTester tester) async {
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      theme: MyTheme.lightTheme,
      home: const Scaffold(),
    ));
    addTearDown(gFFI.dialogManager.dismissAll);
  }

  testWidgets('offers one destination by default and honors opt-out',
      (tester) async {
    await start(tester);
    for (final destination in ['account', 'client', '']) {
      binding.destination = destination;
      binding.remember = null;
      enterPasswordDialog(gFFI.sessionId, gFFI.dialogManager);
      await tester.pumpAndSettle();
      expect(find.text('Remember password'), findsNothing);
      expect(find.text('Your account'),
          destination == 'account' ? findsOneWidget : findsNothing);
      expect(find.text('This device only'),
          destination == 'client' ? findsOneWidget : findsNothing);
      if (destination.isEmpty) {
        expect(find.byType(Checkbox), findsNothing);
      } else {
        expect(tester.widget<Checkbox>(find.byType(Checkbox)).value, isTrue);
        if (destination == 'client') {
          await tester.tap(find.text('Remember this connection'));
          await tester.pump();
        }
      }
      await tester.enterText(find.byType(TextField), 'test');
      await tester.tap(find.text('OK'));
      await tester.pump();
      expect(binding.remember, destination == 'account');
      if (destination == 'client') {
        wrongPasswordDialog(gFFI.sessionId, gFFI.dialogManager,
            're-input-password', 'Wrong password', 'Do you want to enter again?');
        await tester.pumpAndSettle();
        await tester.tap(find.text('Retry'));
        await tester.pumpAndSettle();
        expect(tester.widget<Checkbox>(find.byType(Checkbox)).value, isFalse);
        binding.remember = null;
        await tester.enterText(find.byType(TextField), 'corrected');
        await tester.tap(find.text('OK'));
        await tester.pump();
        expect(binding.remember, isFalse);
      }
      gFFI.dialogManager.dismissAll();
      await tester.pumpAndSettle();
    }
  });

  testWidgets('host reset needs confirmation and reports the host result',
      (tester) async {
    await start(tester);
    clearRememberedConnectionsDialog();
    await tester.pumpAndSettle();
    expect(find.textContaining('disconnect everyone'), findsOneWidget);
    expect(find.textContaining('started with a password'), findsOneWidget);
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(binding.resets, 0);
    for (final result in <bool?, String>{
      true: 'Remembered connections cleared.',
      false: 'Cleared on this host. Server revocation is pending.',
      null: 'The host did not confirm the reset. Try again.',
    }.entries) {
      binding.synced = result.key;
      clearRememberedConnectionsDialog();
      await tester.pumpAndSettle();
      await tester.tap(find.text('Clear'));
      await tester.pumpAndSettle();
      expect(find.text(result.value), findsOneWidget);
      await tester.tap(find.text('OK'));
      await tester.pumpAndSettle();
    }
    expect(binding.resets, 3);
  });
}
