import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/widgets/managed_enrollment.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  Widget instructions(Map<String, dynamic> policy) => MaterialApp(
        home: Scaffold(
          body: Column(
            children: managedEnrollmentInstructions(policy, 'tcdesk', (s) => s),
          ),
        ),
      );

  testWidgets('pending enrollment shows the fingerprint and how to opt out',
      (tester) async {
    final fingerprint = 'ab' * 32;
    await tester.pumpWidget(instructions({
      'state': 'pending',
      'auto_enrollment': 'pending',
      'fingerprint': fingerprint,
    }));
    expect(find.textContaining(fingerprint), findsOneWidget);
    expect(find.textContaining('before approving enrollment'), findsOneWidget);
    expect(find.textContaining('--policy unenroll'), findsOneWidget);
    expect(find.textContaining('--policy identity'), findsNothing);
    expect(find.textContaining('--policy enroll'), findsNothing);
  });

  testWidgets('manual enrollment uses the packaged authority when available',
      (tester) async {
    await tester.pumpWidget(instructions({'state': 'unenrolled'}));
    expect(find.textContaining('--policy identity'), findsOneWidget);
    expect(find.textContaining('--policy enroll <https-origin>'), findsOneWidget);
    expect(find.textContaining('--policy unenroll'), findsOneWidget);

    await tester.pumpWidget(instructions({
      'state': 'unenrolled',
      'auto_enrollment': 'disabled',
      'authority': 'https://policy.example.org',
    }));
    expect(find.text('Automatic enrollment is disabled.'), findsOneWidget);
    expect(find.textContaining('--policy enroll https://policy.example.org'),
        findsOneWidget);
  });

  testWidgets('managed devices only need the unenroll command after approval',
      (tester) async {
    await tester.pumpWidget(instructions({
      'state': 'active',
      'fingerprint': 'ab' * 32,
    }));
    expect(find.textContaining('--policy unenroll'), findsOneWidget);
    expect(find.textContaining('--policy identity'), findsNothing);
    expect(find.textContaining('--policy enroll'), findsNothing);
  });
}
