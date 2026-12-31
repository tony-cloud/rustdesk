import 'package:flutter/material.dart';

import '../../utils/connection_origin.dart';

class ConnectionLocation extends StatelessWidget {
  final ConnectionOrigin origin;
  final String Function(String) translate;

  const ConnectionLocation(this.origin, {super.key, required this.translate});

  @override
  Widget build(BuildContext context) {
    if (!origin.visible) return const SizedBox.shrink();
    final ip = origin.displayIp;
    final address = Text(ip,
        textDirection: TextDirection.ltr,
        style: const TextStyle(fontSize: 12),
        maxLines: 1,
        overflow: TextOverflow.ellipsis);
    if (!origin.showLocation) return Tooltip(message: ip, child: address);
    return FutureBuilder<String?>(
      key: ObjectKey(origin),
      future: origin.location,
      builder: (context, snapshot) {
        final place = snapshot.data;
        final detail = origin.isPrivate
            ? translate('Private network')
            : snapshot.connectionState == ConnectionState.waiting
                ? '…'
                : place == null
                    ? translate('Location unavailable')
                    : place;
        final tooltip = place == null
            ? detail
            : "${translate('Approximate location')}\n$place";
        return Tooltip(
          message: ip.isEmpty ? tooltip : '$ip\n$tooltip',
          child: Row(
            children: [
              if (ip.isNotEmpty) ...[
                Flexible(child: address),
                const SizedBox(width: 8),
              ],
              Expanded(
                child: Text(detail,
                    style: const TextStyle(fontSize: 12),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis),
              ),
            ],
          ),
        );
      },
    );
  }
}
