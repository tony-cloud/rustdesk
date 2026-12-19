class PortForwardRule {
  final int signedLocalPort;
  final String remoteHost;
  final int remotePort;

  PortForwardRule._(this.signedLocalPort, this.remoteHost, this.remotePort);

  PortForwardRule.fromJson(List<dynamic> json)
      : this._(json[0] as int, json[1] as String, json[2] as int);

  int get localPort => signedLocalPort.abs();
  String get protocol => signedLocalPort < 0 ? 'UDP' : 'TCP';

  static PortForwardRule parse(String local, String host, String remote,
      {required bool udp, Iterable<PortForwardRule> existing = const []}) {
    final localPort = int.tryParse(local);
    final remotePort = int.tryParse(remote);
    if (localPort == null ||
        localPort < 1 ||
        localPort > 65535 ||
        remotePort == null ||
        remotePort < 1 ||
        remotePort > 65535) {
      throw const FormatException('Invalid port');
    }
    host = host.trim();
    // One UDP rule puts every target in the same typed login request.
    if (udp || existing.any((rule) => rule.signedLocalPort < 0)) {
      for (final target in [host, ...existing.map((rule) => rule.remoteHost)]) {
        if (target.isNotEmpty && !_validHost(target)) {
          throw FormatException('Invalid format', target);
        }
      }
    }
    return PortForwardRule._(udp ? -localPort : localPort,
        host.isEmpty ? 'localhost' : host, remotePort);
  }

  static bool _validHost(String host) {
    if (host.length > 253) return false;
    if (host.contains(':')) {
      if (host.startsWith('[') && host.endsWith(']')) {
        host = host.substring(1, host.length - 1);
      }
      try {
        Uri.parseIPv6Address(host);
        return true;
      } on FormatException {
        return false;
      }
    }
    if (host.endsWith('.')) host = host.substring(0, host.length - 1);
    return host.split('.').every(RegExp(r'^[a-zA-Z0-9_-]{1,63}$').hasMatch);
  }
}
