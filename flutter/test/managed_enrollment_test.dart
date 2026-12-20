import 'package:flutter/material.dart';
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

  testWidgets('pending enrollment shows the fingerprint for approval',
      (tester) async {
    final fingerprint = 'ab' * 32;
    await tester.pumpWidget(instructions({
      'state': 'pending',
      'auto_enrollment': 'pending',
      'fingerprint': fingerprint,
    }));
    expect(find.textContaining(fingerprint), findsOneWidget);
    expect(find.textContaining('before approving enrollment'), findsOneWidget);
    expect(find.textContaining('--policy'), findsNothing);
    expect(find.textContaining('To stop automatic enrollment'), findsNothing);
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
    expect(find.text('Unable to sync managed settings.'), findsOneWidget);
    expect(find.textContaining('policy.example.org'), findsNothing);
    expect(find.textContaining('--policy'), findsNothing);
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
