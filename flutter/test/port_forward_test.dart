import 'package:flutter_hbb/desktop/pages/port_forward_rule.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('TCP and UDP can forward the same port and reload independently', () {
    for (final udp in [false, true]) {
      final rule = PortForwardRule.parse('53', '', '65535', udp: udp);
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
      expect(() => PortForwardRule.parse(port, '', '1', udp: true),
          throwsFormatException);
      expect(() => PortForwardRule.parse('1', '', port, udp: false),
          throwsFormatException);
    }
    final rule = PortForwardRule.parse('65535', ' host ', '1', udp: true);
    expect(rule.signedLocalPort, -65535);
    expect(rule.remoteHost, 'host');
    expect(rule.remotePort, 1);
  });

  test('mixed login requires valid hosts on new and existing rules', () {
    final udp = PortForwardRule.parse('53', ' [::1] ', '53', udp: true);
    expect(udp.remoteHost, '[::1]');
    for (final host in ['::1', 'dns_1.lan.', 'localhost', '   ']) {
      expect(
          PortForwardRule.parse('80', host, '80', udp: false, existing: [udp])
              .remoteHost,
          host.trim().isEmpty ? 'localhost' : host);
    }
    for (final host in ['bad host', 'host:80', 'a..b', '[::1', 'fe80::1%en0']) {
      expect(() => PortForwardRule.parse('53', host, '53', udp: true),
          throwsFormatException);
      expect(
          () => PortForwardRule.parse('80', host, '80',
              udp: false, existing: [udp]),
          throwsFormatException);
    }
    final tcp = PortForwardRule.parse('80', 'fe80::1%en0', '80', udp: false);
    expect(
        () => PortForwardRule.parse('53', '', '53', udp: true, existing: [tcp]),
        throwsFormatException);
  });
}
