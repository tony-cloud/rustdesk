import 'dart:convert';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:uuid/uuid.dart';

class ManagedBranding {
  final String title;
  final Uint8List? logo;
  final Color accent;
  final String preferenceKey;
  final bool hasOverride;

  const ManagedBranding._(
      this.title, this.logo, this.accent, this.preferenceKey, this.hasOverride);

  factory ManagedBranding.load(
      String raw, String defaultTitle, String Function(String) readPreference,
      {String? webScope}) {
    Map<String, dynamic> data = {};
    try {
      final decoded = jsonDecode(raw);
      if (decoded is Map<String, dynamic>) data = decoded;
    } on FormatException {
      // A client without cached branding can still use a local color.
    }
    final tenant = data['tenant_guid'];
    final assigned = tenant is String && tenant.isNotEmpty;
    final key = webScope == null
        ? (assigned ? 'desktop-accent-$tenant' : 'desktop-accent')
        : webScope.isEmpty
            ? ''
            : 'web-accent-$webScope-${assigned ? tenant : ''}';
    final personal = key.isEmpty ? null : _color(readPreference(key));
    final title = data['client_title'];
    final logo = data['logo_png'];
    Uint8List? png;
    if (assigned && logo is String && logo.length <= 300 * 1024 * 4 ~/ 3) {
      try {
        png = base64Decode(logo);
      } on FormatException {
        // Fall back to the packaged logo.
      }
    }
    return ManagedBranding._(
      assigned && title is String && title.trim().isNotEmpty
          ? title.trim()
          : defaultTitle,
      png,
      personal ??
          (assigned ? _color(data['accent_color']) : null) ??
          const Color(0xFF007ACC),
      key,
      personal != null,
    );
  }

  static String webAccountScope(String api, String name) {
    if (api.isEmpty || name.isEmpty) return '';
    // Keep the account and API path out of browser preference names.
    return const Uuid()
        .v5(Uuid.NAMESPACE_URL, Uri.encodeComponent(jsonEncode([api, name])));
  }

  static Color? _color(Object? value) {
    if (value is! String || !RegExp(r'^#[0-9a-fA-F]{6}$').hasMatch(value)) {
      return null;
    }
    return Color(0xff000000 | int.parse(value.substring(1), radix: 16));
  }

  static String hex(Color color) =>
      '#${color.value.toRadixString(16).padLeft(8, '0').substring(2).toUpperCase()}';

  static Color foreground(Color fill) =>
      fill.computeLuminance() > 0.179 ? Colors.black : Colors.white;

  ThemeData theme(ThemeData base) {
    // Preserve the chosen fill. Links and selection labels sit on cards instead.
    final surface = base.cardColor.computeLuminance() + 0.05;
    final target =
        base.brightness == Brightness.dark ? Colors.white : Colors.black;
    var ink = accent;
    for (int step = 1; step <= 20; step++) {
      final level = ink.computeLuminance() + 0.05;
      if (level / surface >= 4.5 || surface / level >= 4.5) break;
      ink = Color.lerp(accent, target, step / 20)!;
    }
    final buttons = base.elevatedButtonTheme.style ?? const ButtonStyle();
    return base.copyWith(
      primaryColor: accent,
      colorScheme: base.colorScheme.copyWith(
        primary: ink,
        onPrimary: foreground(ink),
        secondary: ink,
        onSecondary: foreground(ink),
      ),
      elevatedButtonTheme: ElevatedButtonThemeData(
        style: buttons.copyWith(
          backgroundColor: MaterialStateProperty.resolveWith((states) =>
              states.contains(MaterialState.disabled)
                  ? buttons.backgroundColor?.resolve(states)
                  : accent),
          foregroundColor: MaterialStateProperty.resolveWith((states) =>
              states.contains(MaterialState.disabled)
                  ? buttons.foregroundColor?.resolve(states)
                  : foreground(accent)),
        ),
      ),
    );
  }
}

class DesktopBrandHeader extends StatelessWidget {
  final ManagedBranding branding;

  const DesktopBrandHeader(this.branding, {super.key});

  @override
  Widget build(BuildContext context) {
    final fallback = DecoratedBox(
      decoration: BoxDecoration(
        color: Theme.of(context).brightness == Brightness.dark
            ? Colors.white
            : Colors.transparent,
        borderRadius: BorderRadius.circular(6),
      ),
      child: Image.asset('assets/tonycloud.png', fit: BoxFit.contain),
    );
    final bytes = branding.logo;
    return Padding(
      padding: const EdgeInsets.fromLTRB(12, 12, 12, 0),
      child: Column(
        children: [
          ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 240),
            child: AspectRatio(
              aspectRatio: 4,
              child: bytes == null
                  ? fallback
                  : Image.memory(bytes,
                      fit: BoxFit.contain,
                      errorBuilder: (_, __, ___) => fallback),
            ),
          ),
          const SizedBox(height: 4),
          Tooltip(
            message: branding.title,
            child: Text(branding.title,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: Theme.of(context).textTheme.titleMedium),
          ),
        ],
      ),
    );
  }
}
