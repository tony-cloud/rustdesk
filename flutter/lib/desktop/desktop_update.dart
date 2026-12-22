import 'dart:io';
import 'dart:math' show max;

import 'package:http/http.dart' as http;
import 'package:path/path.dart' as path;

const _timeout = Duration(seconds: 30);
const _maxBytes = 512 * 1024 * 1024;
const _arch = r'(?:x86_64|aarch64|armv7)';

String _packageName(String url, String operatingSystem) {
  final suffix = switch (operatingSystem) {
    'windows' => r'(?:x86_64|aarch64)\.(?:exe|msi)',
    'macos' => r'(?:x86_64|aarch64)\.dmg',
    'linux' => '(?:$_arch'
        r'\.(?:deb|flatpak|AppImage)|'
        r'\d+\.'
        '$_arch'
        r'(?:-suse)?\.rpm|\d+-x86_64\.pkg\.tar\.zst)',
    _ => throw const FormatException('Unsupported update platform'),
  };
  final match = RegExp(
    r'^https://github\.com/tony-cloud/rustdesk/releases/download/'
    r'v?((?:0|[1-9]\d{0,4})(?:\.(?:0|[1-9]\d{0,4})){2})/'
    r'(tcdesk-\1-'
    '$suffix'
    r')$',
  ).firstMatch(url);
  if (match == null ||
      match[1] == '0.0.0' ||
      match[1]!.split('.').any((n) => int.parse(n) > 65535)) {
    throw const FormatException('Invalid update URL');
  }
  return match[2]!;
}

Future<void> _markDownload(File file, String url) async {
  if (Platform.isWindows) {
    await File('${file.path}:Zone.Identifier')
        .writeAsString('[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=$url\r\n');
  } else if (Platform.isMacOS) {
    final timestamp =
        (DateTime.now().millisecondsSinceEpoch ~/ 1000).toRadixString(16);
    for (final (key, value) in [
      ('com.apple.quarantine', '0083;$timestamp;TcDesk;'),
      (
        'com.apple.metadata:kMDItemWhereFroms',
        '<plist version="1.0"><array><string>$url</string></array></plist>'
      ),
    ]) {
      final result =
          await Process.run('/usr/bin/xattr', ['-w', key, value, file.path]);
      if (result.exitCode != 0) {
        throw FileSystemException(result.stderr.toString(), file.path);
      }
    }
  }
}

Future<http.StreamedResponse> _request(http.Client client, Uri url) async {
  final request = http.Request('GET', url)..followRedirects = false;
  return client.send(request).timeout(_timeout);
}

Future<File> downloadDesktopUpdate(
    String url, Directory downloads, http.Client client,
    {required String operatingSystem}) async {
  final name = _packageName(url, operatingSystem);
  var response = await _request(client, Uri.parse(url));
  if (response.isRedirect) {
    final location = Uri.tryParse(response.headers['location'] ?? '');
    await response.stream.listen(null).cancel();
    if (location == null ||
        location.scheme != 'https' ||
        location.userInfo.isNotEmpty ||
        location.hasPort ||
        location.hasFragment ||
        !const {
          'release-assets.githubusercontent.com',
          'objects.githubusercontent.com'
        }.contains(location.host) ||
        !location.path.startsWith('/github-production-release-asset/')) {
      throw const FormatException('Invalid update redirect');
    }
    response = await _request(client, location);
  }
  if (response.statusCode != HttpStatus.ok) {
    throw HttpException('HTTP ${response.statusCode}');
  }
  final size = response.contentLength;
  if (size == null ||
      size <= 0 ||
      size > _maxBytes ||
      (response.headers['content-type'] ?? '').toLowerCase().contains('html')) {
    throw const FormatException('Invalid package response');
  }

  final signature = switch (name.split('.').last) {
    'exe' => 'MZ',
    'msi' => '\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1',
    'dmg' => 'koly\x00\x00\x00\x04\x00\x00\x02\x00',
    'deb' => '!<arch>\n',
    'rpm' => '\xed\xab\xee\xdb',
    'AppImage' => '\x7fELF',
    'flatpak' => 'flatpak\x00',
    'zst' => '\x28\xb5\x2f\xfd',
    _ => throw const FormatException('Unknown package'),
  };
  // The UDIF v4 signature and header size are in the final 512 bytes.
  final offset = name.endsWith('.dmg') ? size - 512 : 0;
  if (offset < 0) throw const FormatException('Incomplete disk image');
  await downloads.create(recursive: true);
  final staging = await downloads.createTemp('.tcdesk-');
  try {
    final partial = File(path.join(staging.path, '$name.part'));
    final output = await partial.open(mode: FileMode.write);
    var received = 0;
    try {
      await for (final bytes in response.stream.timeout(_timeout)) {
        if (received + bytes.length > size) {
          throw const FormatException('Package exceeds advertised size');
        }
        for (var i = max(0, offset - received);
            i < bytes.length && received + i < offset + signature.length;
            i++) {
          if (bytes[i] != signature.codeUnitAt(received + i - offset)) {
            throw const FormatException('Invalid package format');
          }
        }
        await output.writeFrom(bytes);
        received += bytes.length;
      }
      if (received != size || received < signature.length) {
        throw const FormatException('Incomplete package');
      }
    } finally {
      await output.close();
    }
    await _markDownload(partial, url);
    // Reserve the final name exclusively before publishing the completed file.
    final target = File(path.join(downloads.path, name));
    await target.create(exclusive: true);
    try {
      return await partial.rename(target.path);
    } catch (_) {
      await target.delete();
      rethrow;
    }
  } finally {
    await staging.delete(recursive: true);
  }
}
