import 'dart:async';
import 'dart:convert';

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
        expect(find.text(ip), findsNothing);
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
    expect(find.text('8.8.8.8'), findsNothing);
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
    expect(find.text('Sydney, New South Wales, Australia'), findsOneWidget);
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
    expect(find.text('US'), findsOneWidget);
  });

  testWidgets('location alone never exposes the address in text or tooltip',
      (tester) async {
    const ip = '120.200.18.39';
    for (final status in [
      '',
      '{',
      '{}',
      jsonEncode({'show-connection-ip': 'true'}),
    ]) {
      await tester.pumpWidget(card(ConnectionOrigin(
          ip, (value) async => {'ip': value, 'city': 'Sydney'},
          cardSettings: status)));
      await tester.pumpAndSettle();
      expect(find.text('Sydney'), findsOneWidget);
      expect(find.textContaining(ip), findsNothing);
      expect(find.byTooltip('Approximate location\nSydney'), findsOneWidget);
    }
  });

  testWidgets('IP only masks the host and skips location lookup',
      (tester) async {
    final sent = <String>[];
    final status = jsonEncode({
      'show-connection-location': false,
      'show-connection-ip': true,
    });
    for (final entry in {
      '120.200.18.39': '120.200.18.*',
      '::ffff:120.200.18.39': '120.200.18.*',
      '2606:4700::1111': '2606:4700:0:0:*',
      '2606:4700:a:b:1:2:3:4': '2606:4700:a:b:*',
    }.entries) {
      await tester.pumpWidget(card(ConnectionOrigin(entry.key, (value) async {
        sent.add(value);
        return null;
      }, cardSettings: status)));
      expect(find.text(entry.value), findsOneWidget);
      expect(find.byTooltip(entry.value), findsOneWidget);
      expect(find.byType(Text), findsOneWidget);
    }
    expect(sent, isEmpty);
  });

  testWidgets('location and tooltip follow IP masking and visibility',
      (tester) async {
    const ip = '120.200.18.39';
    for (final mask in [true, false]) {
      await tester.pumpWidget(card(ConnectionOrigin(
          ip, (value) async => {'ip': value, 'city': 'Sydney'},
          cardSettings: jsonEncode({
            'show-connection-ip': true,
            'mask-connection-ip': mask,
          }))));
      await tester.pumpAndSettle();
      final address = mask ? '120.200.18.*' : ip;
      expect(find.text(address), findsOneWidget);
      expect(find.text('Sydney'), findsOneWidget);
      expect(find.byTooltip('$address\nApproximate location\nSydney'),
          findsOneWidget);
    }

    final sent = <String>[];
    await tester.pumpWidget(card(ConnectionOrigin(ip, (value) async {
      sent.add(value);
      return null;
    }, cardSettings: jsonEncode({
      'show-connection-location': false,
      'show-connection-ip': false,
    }))));
    expect(sent, isEmpty);
    expect(find.byType(Text), findsNothing);
    expect(find.byType(Tooltip), findsNothing);
  });
}
