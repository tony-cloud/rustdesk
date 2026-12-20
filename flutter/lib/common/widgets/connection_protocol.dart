import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/desktop/widgets/popup_menu.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:get/get.dart';

class ConnectionProtocols {
  static const _key = 'connection-protocol';
  static final _relay = RegExp(r'[/\\]r(?=@|$)');

  final String id;
  final Set<String> available;
  final String selected;

  ConnectionProtocols._(this.id, this.available, this.selected);

  static ConnectionProtocols? read(String peer) {
    if (isWeb || peer.isEmpty) return null;
    // PeerConfig uses id@server without the relay suffix or the server key.
    final target = peer.split('?').first;
    final id = target.replaceFirst(_relay, '');
    final address = target == id ? id : '$id/r';
    final protocols = bind.mainGetCommonSync(key: 'desktop-protocols:$address');
    if (protocols.isEmpty) return null;
    final saved = bind.mainGetPeerOptionSync(id: id, key: _key);
    return ConnectionProtocols._(
        id, protocols.split(',').toSet(), saved.isEmpty ? 'auto' : saved);
  }

  // Keep an unavailable saved choice visible until the user picks another.
  Iterable<String> get choices => {...available, selected};

  Widget label(String value, [TextStyle? style]) {
    final name = switch (value) {
      'auto' => translate('Auto'),
      'tcp' => 'TCP',
      'udp' => 'UDP (KCP, IPv6)',
      'webrtc' => 'WebRTC',
      'quic' => 'QUIC',
      _ => translate('Unsupported'),
    };
    if (!available.contains(value)) {
      return Text('$name (${translate('Not available')})', style: style);
    }
    final text = Text(name, style: style);
    if (value == 'auto' && available.contains('udp')) {
      return Tooltip(
          message: translate(
              'Auto tries direct connections in parallel and falls back to relay.'),
          child: text);
    }
    return text;
  }

  Future<void> saveForSession(FFI ffi, String value) => bind.sessionPeerOption(
      sessionId: ffi.sessionId, name: _key, value: value);

  Future<void> saveForPeer(String value) =>
      bind.mainSetPeerOption(id: id, key: _key, value: value);

  MenuEntrySubMenu<String> peerMenu(EdgeInsets? padding) {
    return MenuEntrySubMenu<String>(
      text: translate('Connection protocol'),
      padding: padding,
      arrowScale: 1,
      dismissParentOnCanceled: true,
      entries: [
        for (final value in choices)
          MenuEntryButton<String>(
            padding: padding,
            enabled: available.contains(value).obs,
            dismissOnClicked: true,
            childBuilder: (style) => Row(children: [
              label(value, style),
              const Spacer(),
              if (value == selected) const Icon(Icons.check, size: 16),
            ]),
            proc: () => saveForPeer(value),
          ),
      ],
    );
  }
}
