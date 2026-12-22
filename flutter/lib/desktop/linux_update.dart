import 'dart:io';

import 'package:http/http.dart' as http;

const _timeout = Duration(seconds: 30);
const _maxBytes = 512 * 1024 * 1024;
const _arch = r'(?:x86_64|aarch64|armv7)';
final _asset = RegExp(
  r'^https://github\.com/tony-cloud/rustdesk/releases/download/'
  r'v?((?:0|[1-9]\d{0,4})(?:\.(?:0|[1-9]\d{0,4})){2})/'
  r'(tcdesk-\1-'
  '(?:$_arch'
  r'\.(?:deb|flatpak|AppImage)|'
  r'\d+\.'
  '$_arch'
  r'(?:-suse)?\.rpm|\d+-x86_64\.pkg\.tar\.zst))$',
);

Future<http.StreamedResponse> _request(http.Client client, Uri url) async {
  final request = http.Request('GET', url)..followRedirects = false;
  return client.send(request).timeout(_timeout);
}

Future<File> downloadLinuxUpdate(
    String url, Directory downloads, http.Client client) async {
  final match = _asset.firstMatch(url);
  if (match == null ||
      match[1] == '0.0.0' ||
      match[1]!.split('.').any((n) => int.parse(n) > 65535)) {
    throw const FormatException('Invalid update URL');
  }
  final name = match[2]!;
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
    'deb' => '!<arch>\n',
    'rpm' => '\xed\xab\xee\xdb',
    'AppImage' => '\x7fELF',
    'flatpak' => 'flatpak\x00',
    'zst' => '\x28\xb5\x2f\xfd',
    _ => throw const FormatException('Unknown package'),
  };
  await downloads.create(recursive: true);
  final staging = await downloads.createTemp('.tcdesk-');
  try {
    final partial = File('${staging.path}/$name');
    final output = await partial.open(mode: FileMode.write);
    var received = 0;
    try {
      await for (final bytes in response.stream.timeout(_timeout)) {
        if (received + bytes.length > size) {
          throw const FormatException('Package exceeds advertised size');
        }
        for (var i = 0;
            i < bytes.length && received + i < signature.length;
            i++) {
          if (bytes[i] != signature.codeUnitAt(received + i)) {
            throw const FormatException('Invalid package header');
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
    // Reserve the final name exclusively before publishing the completed file.
    final target = File('${downloads.path}/$name');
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
