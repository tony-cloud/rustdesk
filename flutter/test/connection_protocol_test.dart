import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/connection_protocol.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

import 'request_approval_menu_test.dart' as menu;

class _Binding extends Fake implements RustdeskImpl {
  String protocols = 'auto,tcp,udp,webrtc';
  final saved = <String, String>{};

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;

  @override
  String mainGetCommonSync({required String key, dynamic hint}) => protocols;

  @override
  String mainGetPeerOptionSync(
          {required String id, required String key, dynamic hint}) =>
      saved['$id/$key'] ?? '';

  @override
  Future<void> mainSetPeerOption(
      {required String id,
      required String key,
      required String value,
      dynamic hint}) async {
    saved['$id/$key'] = value;
  }
}

void main() {
  testWidgets('the peer menu saves a protocol for just the selected ID',
      (tester) async {
    final binding = _Binding();
    platformFFI.setBindingForTesting(binding);
    final protocols = ConnectionProtocols.read('123456')!;
    await menu.openMenu(tester, [], extraEntries: [protocols.peerMenu(null)]);
    await tester.tap(find.text('Connection protocol'));
    await tester.pumpAndSettle();
    expect(find.text('Auto'), findsOneWidget);
    expect(find.text('QUIC'), findsNothing);
    await tester.tap(find.text('UDP (KCP, IPv6)'));
    await tester.pumpAndSettle();
    expect(binding.saved['123456/connection-protocol'], 'udp');
    expect(ConnectionProtocols.read('123456')!.selected, 'udp');
    expect(ConnectionProtocols.read('987654')!.selected, 'auto');
  });

  testWidgets('an unavailable saved protocol can be reset before reconnecting',
      (tester) async {
    final binding = _Binding()..saved['123456/connection-protocol'] = 'quic';
    platformFFI.setBindingForTesting(binding);
    final protocols = ConnectionProtocols.read('123456/r')!;
    await menu.openMenu(tester, [], extraEntries: [protocols.peerMenu(null)]);
    await tester.tap(find.text('Connection protocol'));
    await tester.pumpAndSettle();
    final quic = tester
        .element(find.text('QUIC (Not available)'))
        .findAncestorWidgetOfExactType<TextButton>()!;
    expect(quic.onPressed, isNull);
    await tester.tap(find.text('Auto'));
    await tester.pumpAndSettle();
    expect(binding.saved['123456/connection-protocol'], 'auto');
  });
}
