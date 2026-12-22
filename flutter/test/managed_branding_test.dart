import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/widgets/managed_branding.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('a personal accent follows its tenant and resets to the current default',
      () {
    final local = <String, String>{};
    ManagedBranding load(String tenant, String accent) => ManagedBranding.load(
        jsonEncode({'tenant_guid': tenant, 'accent_color': accent}),
        'TcDesk',
        (key) => local[key] ?? '');

    final first = load('one', '#ffee11');
    expect(first.accent, const Color(0xffffee11));
    local[first.preferenceKey] = '#03AACC';
    expect(load('one', '#001122').accent, const Color(0xff03aacc));
    expect(load('two', '#222222').accent, const Color(0xff222222));
    local[first.preferenceKey] = '';
    expect(load('one', '#001122').accent, const Color(0xff001122));
    expect(load('one', 'invalid').accent, const Color(0xff007acc));
  });

  test('buttons and selected text stay legible in either theme', () {
    double contrast(Color a, Color b) {
      final x = a.computeLuminance() + 0.05;
      final y = b.computeLuminance() + 0.05;
      return x > y ? x / y : y / x;
    }

    for (final color in ['#FFFFFF', '#000000', '#007ACC']) {
      final brand = ManagedBranding.load('{}', 'TcDesk', (_) => color);
      for (final brightness in Brightness.values) {
        final theme = brand.theme(ThemeData(brightness: brightness));
        final style = theme.elevatedButtonTheme.style!;
        final fill = style.backgroundColor!.resolve({})!;
        expect(ManagedBranding.hex(fill), color);
        expect(contrast(fill, style.foregroundColor!.resolve({})!),
            greaterThanOrEqualTo(4.5));
        expect(contrast(theme.cardColor, theme.colorScheme.primary),
            greaterThanOrEqualTo(4.5));
      }
    }
  });

  testWidgets('clearing a tenant restores the packaged logo and client title',
      (tester) async {
    Future<void> show(String raw) async {
      final brand = ManagedBranding.load(raw, 'TcDesk', (_) => '');
      await tester.pumpWidget(MaterialApp(
        home: Scaffold(body: DesktopBrandHeader(brand)),
      ));
    }

    await show(jsonEncode({
      'tenant_guid': 'one',
      'client_title': 'North Office',
      'logo_png':
          'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
    }));
    expect(find.text('North Office'), findsOneWidget);
    expect(tester.widget<Image>(find.byType(Image)).image, isA<MemoryImage>());
    await show('{}');
    expect(find.text('TcDesk'), findsOneWidget);
    expect(tester.widget<Image>(find.byType(Image)).image,
        const AssetImage('assets/tonycloud.png'));
  });
}
