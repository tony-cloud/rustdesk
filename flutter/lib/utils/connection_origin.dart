import 'dart:convert';

import 'package:flutter/foundation.dart' show listEquals;
import 'package:uuid/uuid.dart';

Uri? connectionLocationEndpoint(String api) {
  final base = Uri.tryParse(api);
  if (base == null ||
      base.scheme != 'https' ||
      base.host.isEmpty ||
      base.userInfo.isNotEmpty ||
      base.hasQuery ||
      base.hasFragment) {
    return null;
  }
  final host = base.host.replaceFirst(RegExp(r'\.+$'), '');
  if (host == 'rustdesk.com' || host.endsWith('.rustdesk.com')) return null;
  final path = base.path.replaceFirst(RegExp(r'/+$'), '');
  // The native HTTP service indexes in-flight requests by URL.
  return base.replace(
    path: '$path/api/ip-geo/connection',
    queryParameters: {'request': const Uuid().v4()},
  );
}

enum _Scope { private, public, reserved }

List<int> _addressBytes(String ip) {
  if (!ip.contains(':')) return Uri.parseIPv4Address(ip);
  final bytes = Uri.parseIPv6Address(ip);
  if (bytes.take(10).every((byte) => byte == 0) &&
      bytes[10] == 255 &&
      bytes[11] == 255) {
    return bytes.sublist(12);
  }
  return bytes;
}

_Scope _scope(List<int> bytes) {
  if (bytes.length == 16) {
    if ((bytes[0] & 0xfe) == 0xfc ||
        (bytes[0] == 0xfe && (bytes[1] & 0xc0) == 0x80)) {
      return _Scope.private;
    }
    // Only ordinary global unicast addresses can have a useful location.
    final prefix = bytes[0] * 256 + bytes[1];
    if (prefix < 0x2000 ||
        prefix > 0x3fff ||
        (prefix == 0x2001 &&
            (bytes[2] < 2 || (bytes[2] == 0x0d && bytes[3] == 0xb8))) ||
        prefix == 0x2002 ||
        (prefix == 0x3fff && bytes[2] < 16)) {
      return _Scope.reserved;
    }
    return _Scope.public;
  }
  final a = bytes[0], b = bytes[1], c = bytes[2];
  if (a == 10 ||
      (a == 172 && b >= 16 && b <= 31) ||
      (a == 192 && b == 168) ||
      (a == 169 && b == 254)) {
    return _Scope.private;
  }
  if (a == 0 ||
      a == 127 ||
      a >= 224 ||
      (a == 100 && b >= 64 && b <= 127) ||
      (a == 192 && b == 0 && (c == 0 || c == 2)) ||
      (a == 192 && b == 88 && c == 99) ||
      (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100))) ||
      (a == 203 && b == 0 && c == 113)) {
    return _Scope.reserved;
  }
  return _Scope.public;
}

Map<String, dynamic> _visibilitySettings(String raw) {
  if (raw.isEmpty) return const {};
  try {
    final settings = jsonDecode(raw);
    if (settings is Map<String, dynamic>) return settings;
  } on FormatException {
    // Fall back to the same privacy defaults as an unmanaged connection.
  }
  return const {};
}

String _maskIp(List<int> bytes) {
  if (bytes.length == 4) return "${bytes.take(3).join('.')}.*";
  final prefix = [
    for (var i = 0; i < 8; i += 2)
      (bytes[i] * 256 + bytes[i + 1]).toRadixString(16),
  ];
  return "${prefix.join(':')}:*";
}

class ConnectionOrigin {
  final String displayIp;
  final bool showLocation;
  final _Scope _network;
  final Future<String?>? location;

  bool get isPrivate => _network == _Scope.private;
  bool get visible => showLocation || displayIp.isNotEmpty;

  ConnectionOrigin._(
      this.displayIp, this.showLocation, this._network, this.location);

  factory ConnectionOrigin(
      String ip, Future<Map<String, dynamic>?> Function(String) lookup,
      {String cardSettings = ''}) {
    final List<int> bytes;
    try {
      bytes = _addressBytes(ip);
    } on FormatException {
      return ConnectionOrigin._('', false, _Scope.reserved, null);
    }
    final settings = _visibilitySettings(cardSettings);
    final showLocation = settings['show-connection-location'] != false;
    final showIp = settings['show-connection-ip'] == true;
    final maskIp = settings['mask-connection-ip'] != false;
    final network = _scope(bytes);
    return ConnectionOrigin._(
        !showIp
            ? ''
            : maskIp
                ? _maskIp(bytes)
                : ip,
        showLocation,
        network,
        showLocation && network == _Scope.public ? _resolve(ip, lookup) : null);
  }

  static Future<String?> _resolve(
      String ip, Future<Map<String, dynamic>?> Function(String) lookup) async {
    try {
      final data = await lookup(ip);
      if (data == null ||
          !listEquals(_addressBytes(data['ip'] as String), _addressBytes(ip))) {
        return null;
      }
      String field(String key) => (data[key] as String? ?? '').trim();
      final country = field('country');
      final place = {
        field('city'),
        field('subdivision'),
        country.isEmpty ? field('country_code') : country,
      }.where((s) => s.isNotEmpty).join(', ');
      return place.isEmpty ? null : place;
    } catch (_) {
      // A missing or older API must never interrupt connection approval.
      return null;
    }
  }
}
