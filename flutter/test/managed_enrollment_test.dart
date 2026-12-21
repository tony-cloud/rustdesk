import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/desktop/widgets/managed_enrollment.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  Widget instructions(Map<String, dynamic> policy) => MaterialApp(
        home: Scaffold(
          body: Column(
            children: managedEnrollmentInstructions(policy, (s) => s),
          ),
        ),
      );

  testWidgets('pending enrollment allows copying without a verification prompt',
      (tester) async {
    final fingerprint = 'ab' * 32;
    String? copied;
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SystemChannels.platform, (call) async {
      if (call.method == 'Clipboard.setData') copied = call.arguments['text'];
      return null;
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(SystemChannels.platform, null));
    await tester.pumpWidget(instructions({
      'state': 'pending',
      'auto_enrollment': 'pending',
      'fingerprint': fingerprint,
    }));
    expect(find.textContaining(fingerprint), findsOneWidget);
    expect(find.textContaining('verify this fingerprint'), findsNothing);
    expect(find.textContaining('--policy'), findsNothing);
    expect(find.textContaining('To stop automatic enrollment'), findsNothing);
    await tester.tap(find.byIcon(Icons.content_copy_outlined));
    await tester.pump();
    expect(copied, fingerprint);
    expect(find.text('Copied'), findsOneWidget);
  });

  testWidgets('recovery shows guidance and a copyable fingerprint',
      (tester) async {
    const messages = {
      'requesting': 'Requesting enrollment recovery.',
      'pending': 'awaiting administrator approval',
      'conflict': 'administrator to resolve the device identity conflict',
      'rejected': 'recovery request was rejected',
      'independent': 'Keep the original device enrolled',
      'machine-changed': 'The machine has changed',
    };
    final fingerprint = 'cd' * 32;
    const requestId = '520b9720-296b-4165-9da2-22be9fe523de';
    for (final entry in messages.entries) {
      await tester.pumpWidget(instructions({
        'recovery': entry.key,
        'recovery_request_id': requestId,
        'auto_enrollment': 'requesting',
        'fingerprint': fingerprint,
        'recovery_action': '--register-as-new',
      }));
      expect(find.textContaining(entry.value), findsOneWidget);
      expect(find.textContaining('system service'), findsNothing);
      expect(find.textContaining('--register-as-new'), findsNothing);
      expect(find.textContaining(fingerprint), findsOneWidget);
      expect(find.text('Recovery request ID: $requestId'), findsOneWidget);
      expect(find.byIcon(Icons.content_copy_outlined), findsNWidgets(2));
      if (entry.key == 'independent' || entry.key == 'machine-changed') {
        expect(find.textContaining('register this copy'), findsOneWidget);
      }
    }
    await tester.pumpWidget(instructions({'recovery_request_id': requestId}));
    expect(find.textContaining(requestId), findsNothing);
  });

  testWidgets('clipboard failure does not report a successful copy',
      (tester) async {
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SystemChannels.platform, (call) async {
      if (call.method == 'Clipboard.setData') {
        throw PlatformException(code: 'unavailable');
      }
      return null;
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(SystemChannels.platform, null));
    await tester.pumpWidget(instructions({'fingerprint': 'ab' * 32}));
    await tester.tap(find.byIcon(Icons.content_copy_outlined));
    await tester.pump();
    expect(find.text('Failed'), findsOneWidget);
    expect(find.text('Copied'), findsNothing);
  });

  testWidgets('disabled enrollment hides the server and raw errors',
      (tester) async {
    await tester.pumpWidget(instructions({
      'state': 'unenrolled',
      'auto_enrollment': 'disabled',
      'authority': 'https://policy.example.org',
      'error': 'Failed to fetch https://policy.example.org/status',
    }));
    expect(find.text('Automatic enrollment is disabled.'), findsOneWidget);
    expect(find.byIcon(Icons.content_copy_outlined), findsNothing);
    expect(find.text('Unable to sync managed settings.'), findsOneWidget);
    expect(find.textContaining('policy.example.org'), findsNothing);
    expect(find.textContaining('--policy'), findsNothing);
  });

  testWidgets('managed password status shows who can view the password',
      (tester) async {
    const messages = {
      'active':
          'The managed password is active. Server administrators can view it.',
      'pending': 'The managed password is being set up.',
      'expired': 'The managed password has expired.',
      'disabled': 'The managed password is disabled.',
    };
    for (final entry in messages.entries) {
      await tester.pumpWidget(instructions({
        'state': 'active',
        'managed_password': entry.key,
      }));
      expect(find.text(entry.value), findsOneWidget);
      expect(find.byType(IconButton), findsNothing);
    }
    await tester.pumpWidget(instructions({'state': 'active'}));
    expect(find.textContaining('password'), findsNothing);
  });

  testWidgets('approved devices show the fingerprint without an unenroll guide',
      (tester) async {
    final fingerprint = 'ab' * 32;
    await tester.pumpWidget(instructions({
      'state': 'active',
      'fingerprint': fingerprint,
    }));
    expect(find.textContaining(fingerprint), findsOneWidget);
    expect(find.textContaining('To unenroll'), findsNothing);
    expect(find.textContaining('--policy'), findsNothing);
  });
}
