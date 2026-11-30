class WebLaunch {
  const WebLaunch(this.id, this.mode, this.requestApproval);

  final String id;
  final String mode;
  final bool requestApproval;

  static WebLaunch? parse(String link) {
    final url = Uri.tryParse(link);
    if (url == null) return null;

    final id = url.queryParameters['id']?.trim() ?? '';
    if (id.isNotEmpty) return _validId(id) ? WebLaunch(id, 'connect', false) : null;

    final fragment = Uri.tryParse(url.fragment);
    if (fragment == null || fragment.hasAuthority || fragment.hasScheme) return null;
    final segments = fragment.pathSegments.where((part) => part.isNotEmpty).toList();
    final approval = fragment.queryParameters['request-approval'] == 'true';
    if (segments.length == 1 && _validId(segments.first)) {
      return WebLaunch(segments.first, 'connect', approval);
    }
    if (segments.length == 2 &&
        const {'connect', 'play', 'file-transfer', 'view-camera', 'terminal'}
            .contains(segments.first) &&
        _validId(segments.last)) {
      return WebLaunch(segments.last, segments.first, approval);
    }
    if (segments.length == 3 && segments[0] == 'connection' &&
        segments[1] == 'new' && _validId(segments.last)) {
      return WebLaunch(segments.last, 'connect', approval);
    }
    return null;
  }

  static bool _validId(String id) => RegExp(r'^[a-zA-Z0-9_-]{3,128}$').hasMatch(id);
}
