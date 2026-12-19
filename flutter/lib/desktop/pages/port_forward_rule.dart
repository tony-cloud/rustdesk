class PortForwardRule {
  final int signedLocalPort;
  final String remoteHost;
  final int remotePort;

  PortForwardRule._(this.signedLocalPort, this.remoteHost, this.remotePort);

  PortForwardRule.fromJson(List<dynamic> json)
      : this._(json[0] as int, json[1] as String, json[2] as int);

  int get localPort => signedLocalPort.abs();
  String get protocol => signedLocalPort < 0 ? 'UDP' : 'TCP';

  static PortForwardRule? tryParse(String local, String host, String remote,
      {required bool udp}) {
    final localPort = int.tryParse(local);
    final remotePort = int.tryParse(remote);
    if (localPort == null ||
        localPort < 1 ||
        localPort > 65535 ||
        remotePort == null ||
        remotePort < 1 ||
        remotePort > 65535) {
      return null;
    }
    host = host.trim();
    return PortForwardRule._(udp ? -localPort : localPort,
        host.isEmpty ? 'localhost' : host, remotePort);
  }
}
