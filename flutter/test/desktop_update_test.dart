import 'dart:io';

import 'package:flutter_hbb/desktop/desktop_update.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:path/path.dart' as path;

void main() {
  const name = 'tcdesk-1.5.10-x86_64.deb';
  const release =
      'https://github.com/tony-cloud/rustdesk/releases/download/v1.5.10';
  const url = '$release/$name';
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
    final file = await downloadDesktopUpdate(url, downloads, client,
        operatingSystem: 'linux');
    expect(file.path, path.join(downloads.path, name));
    expect(await file.readAsString(), package);
    await file.writeAsString('existing');
    await expectLater(
        downloadDesktopUpdate(url, downloads, client, operatingSystem: 'linux'),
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
          downloadDesktopUpdate(link, downloads, client,
              operatingSystem: 'linux'),
          throwsFormatException);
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
          downloadDesktopUpdate(url, downloads, client,
              operatingSystem: 'linux'),
          throwsA(
              status == 200 ? isA<FormatException>() : isA<HttpException>()));
      expect(await downloads.list().isEmpty, isTrue);
    }
  });

  const msi = '\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1';
  final dmg = 'image datakoly\x00\x00\x00\x04\x00\x00\x02\x00${'\x00' * 500}';

  test('saves Windows installers and macOS disk images for both architectures',
      () async {
    for (final arch in ['x86_64', 'aarch64']) {
      for (final (os, ext, data) in [
        ('windows', 'exe', 'MZ\x90\x00'),
        ('windows', 'msi', msi),
        ('macos', 'dmg', dmg),
      ]) {
        final filename = 'tcdesk-1.5.10-$arch.$ext';
        final link = '$release/$filename';
        final client = MockClient.streaming((request, _) async {
          expect(request.url.toString(), link);
          return http.StreamedResponse(
              Stream.fromIterable(data.codeUnits.map((byte) => [byte])), 200,
              contentLength: data.length);
        });
        final file = await downloadDesktopUpdate(link, downloads, client,
            operatingSystem: os);
        expect(file.path, path.join(downloads.path, filename));
        expect(await file.readAsBytes(), data.codeUnits);
        if (Platform.isWindows && os == 'windows') {
          final zone =
              await File('${file.path}:Zone.Identifier').readAsString();
          expect(zone, contains('ZoneId=3\r\nHostUrl=$link\r\n'));
        } else if (Platform.isMacOS && os == 'macos') {
          final attributes =
              await Process.run('/usr/bin/xattr', ['-l', file.path]);
          expect(attributes.stdout, contains('com.apple.quarantine: 0083;'));
          expect(attributes.stdout, contains(link));
        }
      }
    }
  });

  test('rejects other platforms, HTML, wrong installer types and fake trailers',
      () async {
    for (final (os, ext, data) in [
      ('windows', 'dmg', dmg),
      ('macos', 'exe', 'MZ'),
      ('windows', 'exe', msi),
      ('windows', 'msi', 'MZ'),
      ('windows', 'exe', '<html>error</html>'),
      ('macos', 'dmg', 'koly'),
      ('macos', 'dmg', 'koly${'\x00' * 512}'),
    ]) {
      final client = MockClient.streaming((_, __) async =>
          http.StreamedResponse(Stream.value(data.codeUnits), 200,
              contentLength: data.length));
      await expectLater(
          downloadDesktopUpdate(
              '$release/tcdesk-1.5.10-aarch64.$ext', downloads, client,
              operatingSystem: os),
          throwsFormatException);
    }
    expect(await downloads.list().isEmpty, isTrue);
  });
}
