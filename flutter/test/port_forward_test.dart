import 'package:flutter_hbb/desktop/pages/port_forward_rule.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('TCP and UDP can forward the same port and reload independently', () {
    for (final udp in [false, true]) {
      final rule = PortForwardRule.tryParse('53', '', '65535', udp: udp)!;
      expect(rule.signedLocalPort, udp ? -53 : 53);
      expect(rule.remoteHost, 'localhost');
      expect(rule.remotePort, 65535);
      final saved = PortForwardRule.fromJson(
          [rule.signedLocalPort, rule.remoteHost, rule.remotePort]);
      expect(saved.protocol, udp ? 'UDP' : 'TCP');
      expect(saved.localPort, 53);
      expect(saved.signedLocalPort, rule.signedLocalPort);
    }
  });

  test('both ports must be in the range 1 to 65535', () {
    for (final port in ['', '-1', '0', '65536']) {
      expect(PortForwardRule.tryParse(port, '', '1', udp: true), isNull);
      expect(PortForwardRule.tryParse('1', '', port, udp: false), isNull);
    }
    final rule = PortForwardRule.tryParse('65535', ' host ', '1', udp: true)!;
    expect(rule.signedLocalPort, -65535);
    expect(rule.remoteHost, 'host');
    expect(rule.remotePort, 1);
  });
}
