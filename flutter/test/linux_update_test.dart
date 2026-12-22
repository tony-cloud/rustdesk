import 'dart:io';

import 'package:flutter_hbb/desktop/linux_update.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';

void main() {
  const name = 'tcdesk-1.5.10-x86_64.deb';
  const url =
      'https://github.com/tony-cloud/rustdesk/releases/download/v1.5.10/$name';
  const asset =
      'https://release-assets.githubusercontent.com/github-production-release-asset/123/abc?sig=test';
  const package = '!<arch>\ndebian-binary';
  late Directory downloads;

  setUp(() async {
    downloads = await Directory.systemTemp.createTemp('tcdesk-download-');
  });
  tearDown(() => downloads.delete(recursive: true));

  test('saves the redirected DEB in Downloads without replacing a file',
      () async {
    final client = MockClient.streaming((request, _) async {
      expect(request.followRedirects, isFalse);
      if (request.url.toString() == url) {
        return http.StreamedResponse(const Stream.empty(), 302,
            isRedirect: true, headers: {'location': asset});
      }
      expect(request.url.toString(), asset);
      return http.StreamedResponse(
          Stream.fromIterable([
            package.codeUnits.take(2).toList(),
            package.codeUnits.sublist(2)
          ]),
          200,
          contentLength: package.length);
    });
    final file = await downloadLinuxUpdate(url, downloads, client);
    expect(file.path, '${downloads.path}/$name');
    expect(await file.readAsString(), package);
    await file.writeAsString('existing');
    await expectLater(downloadLinuxUpdate(url, downloads, client),
        throwsA(isA<FileSystemException>()));
    expect(await file.readAsString(), 'existing');
    expect(await downloads.list().length, 1);
  });

  test('rejects release pages, mismatched packages and third-party redirects',
      () async {
    final client = MockClient.streaming((request, _) async {
      expect(request.url.toString(), url);
      return http.StreamedResponse(const Stream.empty(), 302,
          isRedirect: true, headers: {'location': 'https://example.org/$name'});
    });
    for (final link in [
      'https://github.com/tony-cloud/rustdesk/releases/tag/v1.5.10',
      url.replaceFirst('v1.5.10', 'v1.5.11'),
      url.replaceFirst('.deb', '.html'),
      url,
    ]) {
      await expectLater(
          downloadLinuxUpdate(link, downloads, client), throwsFormatException);
    }
    expect(await downloads.list().isEmpty, isTrue);
  });

  test('leaves no partial package after HTTP errors, HTML or size mismatches',
      () async {
    for (final (status, body, size) in [
      (404, package, package.length),
      (200, '<html>error</html>', 18),
      (200, package, package.length + 1),
      (200, package, 1024 * 1024 * 1024),
    ]) {
      final client = MockClient.streaming((_, __) async =>
          http.StreamedResponse(Stream.value(body.codeUnits), status,
              contentLength: size,
              headers: {'content-type': 'application/octet-stream'}));
      await expectLater(
          downloadLinuxUpdate(url, downloads, client),
          throwsA(
              status == 200 ? isA<FormatException>() : isA<HttpException>()));
      expect(await downloads.list().isEmpty, isTrue);
    }
  });
}
