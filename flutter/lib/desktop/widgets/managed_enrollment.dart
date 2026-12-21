import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

Widget copyableSetting(
  String label,
  String value,
  String Function(String) translate,
) {
  return Row(
    children: [
      Flexible(child: SelectableText('$label: $value')),
      if (value.trim().isNotEmpty)
        Builder(
          builder: (context) => IconButton(
            icon: const Icon(Icons.content_copy_outlined, size: 16),
            visualDensity: VisualDensity.compact,
            tooltip: "${translate('Copy to clipboard')}: $label",
            onPressed: () async {
              var message = 'Copied';
              try {
                await Clipboard.setData(ClipboardData(text: value));
              } on PlatformException {
                message = 'Failed';
              }
              if (!context.mounted) return;
              ScaffoldMessenger.of(context).showSnackBar(SnackBar(
                content: Text(translate(message)),
                duration: const Duration(seconds: 1),
              ));
            },
          ),
        ),
    ],
  );
}

List<Widget> managedEnrollmentInstructions(
  Map<String, dynamic> policy,
  String Function(String) translate,
) {
  const messages = {
    'ready': 'The system service will request enrollment when it starts.',
    'requesting': 'The system service is requesting enrollment.',
    'retrying':
        'Enrollment failed. The system service will retry automatically.',
    'disabled': 'Automatic enrollment is disabled.',
  };
  const recoveryMessages = {
    'requesting': 'Requesting enrollment recovery.',
    'pending': 'Enrollment recovery is awaiting administrator approval.',
    'conflict':
        'Ask your administrator to resolve the device identity conflict.',
    'rejected': 'The enrollment recovery request was rejected.',
    'independent':
        'Keep the original device enrolled. Ask a local administrator to register this copy as a new device.',
    'machine-changed':
        'The machine has changed. Keep the original device enrolled. Ask a local administrator to register this copy as a new device.',
  };
  const passwordMessages = {
    'active':
        'The managed password is active. Server administrators can view it.',
    'pending': 'The managed password is being set up.',
    'expired': 'The managed password has expired.',
    'disabled': 'The managed password is disabled.',
  };
  final recovery = recoveryMessages[policy['recovery']];
  final message = recovery ?? messages[policy['auto_enrollment']];
  final requestId = policy['recovery_request_id'];
  final passwordMessage = passwordMessages[policy['managed_password']];
  final fingerprint = policy['fingerprint'];
  return [
    if (policy['error'] != null)
      Text(translate('Unable to sync managed settings.')),
    if (message != null) Text(translate(message)),
    if (recovery != null && requestId is String && requestId.trim().isNotEmpty)
      copyableSetting(translate('Recovery request ID'), requestId, translate),
    if (passwordMessage != null) Text(translate(passwordMessage)),
    if (fingerprint is String && fingerprint.isNotEmpty)
      copyableSetting(translate('Device policy key fingerprint (SHA-256)'),
          fingerprint, translate),
  ];
}
