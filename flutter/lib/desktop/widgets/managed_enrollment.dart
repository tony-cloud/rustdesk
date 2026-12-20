import 'package:flutter/material.dart';

List<Widget> managedEnrollmentInstructions(
  Map<String, dynamic> policy,
  String executable,
  String Function(String) translate,
) {
  const messages = {
    'ready': 'The system service will request enrollment when it starts.',
    'requesting': 'The system service is requesting enrollment.',
    'pending':
        'Ask your administrator to verify this fingerprint before approving enrollment.',
    'retrying':
        'Enrollment failed. The system service will retry automatically.',
    'disabled': 'Automatic enrollment is disabled.',
  };
  final automatic = policy['auto_enrollment'];
  final message = messages[automatic];
  final fingerprint = policy['fingerprint'];
  if (automatic == null && fingerprint == null) {
    return [
      Text(translate('Run these commands as an OS administrator.')),
      SelectableText('$executable --policy identity\n'
          '$executable --policy enroll <https-origin>\n'
          '$executable --policy unenroll'),
    ];
  }
  final authority = policy['authority'] ?? '<https-origin>';
  return [
    if (message != null) Text(translate(message)),
    if (fingerprint != null)
      SelectableText(
          "${translate('Device policy key fingerprint (SHA-256)')}: $fingerprint"),
    if (automatic == 'disabled') ...[
      Text(translate('Run these commands as an OS administrator.')),
      SelectableText('$executable --policy identity\n'
          '$executable --policy enroll $authority'),
    ] else ...[
      Text(translate(automatic == null
          ? 'To unenroll, run this command as an OS administrator.'
          : 'To stop automatic enrollment, run this command as an OS administrator.')),
      SelectableText('$executable --policy unenroll'),
    ],
  ];
}
