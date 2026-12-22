import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/widgets/managed_branding.dart';
import 'package:flutter_hbb/web/brand_title.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('personal web colors stay with the account, API path and tenant', () {
    final saved = <String, String>{};
    ManagedBranding load(String path, String name, String tenant) =>
        ManagedBranding.load(
            jsonEncode({'tenant_guid': tenant, 'accent_color': '#123456'}),
            'TcDesk',
            (key) => saved[key] ?? '',
            webScope: ManagedBranding.webAccountScope(
                'https://example.org/$path', name));

    final key = load('a', 'Ann', 'one').preferenceKey;
    saved[key] = '#FFCC00';
    expect(load('a', 'Ann', 'one').accent, const Color(0xffffcc00));
    expect(load('a', 'Ben', 'one').accent, const Color(0xff123456));
    expect(load('b', 'Ann', 'one').accent, const Color(0xff123456));
    expect(load('a', 'Ann', 'two').accent, const Color(0xff123456));
    saved.remove(key);
    expect(load('a', 'Ann', 'one').accent, const Color(0xff123456));
  });

  testWidgets('the web header keeps its version when a tenant signs out',
      (tester) async {
    Future<void> show(String raw, String scope) async {
      final brand =
          ManagedBranding.load(raw, 'TcDesk', (_) => '', webScope: scope);
      await tester.pumpWidget(MaterialApp(
        home: Scaffold(appBar: AppBar(title: WebBrandTitle(brand, '1.5.11'))),
      ));
      expect(find.text(' v1.5.11'), findsOneWidget);
    }

    await show(
        jsonEncode({
          'tenant_guid': 'one',
          'client_title': 'North desk',
          'web_title': 'Console',
          'logo_png':
              'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
        }),
        'account');
    expect(find.text('North desk'), findsOneWidget);
    expect(tester.widget<Image>(find.byType(Image)).image, isA<MemoryImage>());
    await show('{}', '');
    expect(find.text('TcDesk'), findsOneWidget);
    expect(tester.widget<Image>(find.byType(Image)).image,
        const AssetImage('assets/tonycloud.png'));
  });
}
