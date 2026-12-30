import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/connection_location.dart';
import 'package:flutter_hbb/utils/connection_origin.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  Widget card(ConnectionOrigin origin, {double width = 270}) => MaterialApp(
        home: Scaffold(
          body: SizedBox(
            width: width,
            child: ConnectionLocation(origin, translate: (s) => s),
          ),
        ),
      );

  test('only a configured HTTPS API gets a unique location URL', () {
    for (final api in [
      '',
      'http://api.example.org',
      'https://admin.rustdesk.com',
      'https://RUSTDESK.COM.',
      'https://user:password@api.example.org',
      'https://api.example.org?route=elsewhere',
      'https://api.example.org#other',
    ]) {
      expect(connectionLocationEndpoint(api), isNull, reason: api);
    }
    const api = 'https://api.example.org/desk/';
    final uri = connectionLocationEndpoint(api)!;
    expect(uri.path, '/desk/api/ip-geo/connection');
    expect(uri.queryParameters.keys, ['request']);
    expect(connectionLocationEndpoint(api), isNot(uri));
  });

  testWidgets('missing, private and reserved IPs never leave the device',
      (tester) async {
    final sent = <String>[];
    for (final ip in [
      '',
      'invalid',
      '192.168.1.5',
      '::ffff:10.0.0.1',
      'fd12::1',
      'fe80::2',
      '100.64.0.1',
      '127.0.0.1',
      '203.0.113.10',
      '2001:db8::1',
      '::1',
    ]) {
      await tester.pumpWidget(card(ConnectionOrigin(ip, (value) async {
        sent.add(value);
        return null;
      })));
      if (ip.isEmpty || ip == 'invalid') {
        expect(find.byType(Text), findsNothing);
      } else {
        expect(find.text(ip), findsOneWidget);
        final private = ip.startsWith('192.') ||
            ip.startsWith('::ffff:') ||
            ip.startsWith('fd') ||
            ip.startsWith('fe');
        expect(find.text(private ? 'Private network' : 'Location unavailable'),
            findsOneWidget);
      }
    }
    expect(sent, isEmpty);
  });

  testWidgets('a late or mismatched lookup cannot label a different card',
      (tester) async {
    final first = Completer<Map<String, dynamic>?>();
    await tester
        .pumpWidget(card(ConnectionOrigin('8.8.8.8', (_) => first.future)));
    expect(find.text('8.8.8.8'), findsOneWidget);
    const ipv6 = '2606:4700:4700::1111';
    final next = ConnectionOrigin(ipv6, (ip) async => {
          'ip': ip,
          'city': 'Sydney',
          'subdivision': 'New South Wales',
          'country': 'Australia',
        });
    await tester.pumpWidget(card(next, width: 160));
    first.complete({'ip': '8.8.8.8', 'city': 'Paris'});
    await tester.pumpAndSettle();
    expect(find.text('≈ Sydney, New South Wales, Australia'), findsOneWidget);
    expect(find.textContaining('Paris'), findsNothing);
    expect(tester.takeException(), isNull);

    await tester.pumpWidget(card(ConnectionOrigin(
        '1.1.1.1', (_) async => {'ip': '8.8.8.8', 'city': 'Paris'})));
    await tester.pumpAndSettle();
    expect(find.text('Location unavailable'), findsOneWidget);
    expect(find.textContaining('Paris'), findsNothing);

    await tester.pumpWidget(card(ConnectionOrigin('::ffff:8.8.4.4',
        (_) async => {'ip': '8.8.4.4', 'country_code': 'US'})));
    await tester.pumpAndSettle();
    expect(find.text('≈ US'), findsOneWidget);
  });
}
