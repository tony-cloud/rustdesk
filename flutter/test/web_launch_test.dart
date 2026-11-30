import 'package:flutter_hbb/web/launch.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('the console query launches only the selected peer ID', () {
    final launch = WebLaunch.parse(
        'https://example.test/webui/?id=123456789&password=secret');
    expect(launch?.id, '123456789');
    expect(launch?.mode, 'connect');
    expect(launch?.requestApproval, isFalse);
    expect(WebLaunch.parse('https://example.test/?id=123%3Fpassword%3Dsecret'),
        isNull);
  });

  test('legacy fragments allow session modes and the approval flag', () {
    final launch = WebLaunch.parse(
        'https://example.test/webui/#/view-camera/peer-id?request-approval=true&password=secret');
    expect(launch?.id, 'peer-id');
    expect(launch?.mode, 'view-camera');
    expect(launch?.requestApproval, isTrue);
    expect(WebLaunch.parse('https://example.test/#/terminal-admin/peer-id'),
        isNull);
  });
}
