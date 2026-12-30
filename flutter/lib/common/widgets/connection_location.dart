import 'package:flutter/material.dart';

import '../../utils/connection_origin.dart';

class ConnectionLocation extends StatelessWidget {
  final ConnectionOrigin origin;
  final String Function(String) translate;

  const ConnectionLocation(this.origin, {super.key, required this.translate});

  @override
  Widget build(BuildContext context) {
    if (origin.ip.isEmpty) return const SizedBox.shrink();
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
                    : '≈ $place';
        final tooltip = place == null
            ? detail
            : "${translate('Approximate location')}\n$place";
        return Tooltip(
          message: '${origin.ip}\n$tooltip',
          child: Row(
            children: [
              Flexible(
                child: Text(origin.ip,
                    textDirection: TextDirection.ltr,
                    style: const TextStyle(fontSize: 12),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis),
              ),
              const SizedBox(width: 8),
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
