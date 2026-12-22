import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/widgets/managed_branding.dart';

class WebBrandTitle extends StatelessWidget {
  final ManagedBranding branding;
  final String version;
  final Widget? customLogo;

  const WebBrandTitle(this.branding, this.version,
      {this.customLogo, super.key});

  @override
  Widget build(BuildContext context) {
    final fallback = customLogo ??
        DecoratedBox(
          decoration: BoxDecoration(
            color: Colors.white,
            borderRadius: BorderRadius.circular(4),
          ),
          child: Image.asset('assets/tonycloud.png', fit: BoxFit.contain),
        );
    final bytes = branding.logo;
    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        Flexible(
          child: SizedBox(
            width: 112,
            height: 32,
            child: bytes == null
                ? fallback
                : Image.memory(bytes,
                    fit: BoxFit.contain,
                    errorBuilder: (_, __, ___) => fallback),
          ),
        ),
        const SizedBox(width: 10),
        Flexible(
          child: Text(branding.title, overflow: TextOverflow.ellipsis),
        ),
        if (version.isNotEmpty) Text(' v$version'),
      ],
    );
  }
}
