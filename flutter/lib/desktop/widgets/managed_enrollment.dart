import 'package:flutter/material.dart';

List<Widget> managedEnrollmentInstructions(
  Map<String, dynamic> policy,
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
  return [
    if (policy['error'] != null)
      Text(translate('Unable to sync managed settings.')),
    if (message != null) Text(translate(message)),
    if (fingerprint != null)
      SelectableText(
          "${translate('Device policy key fingerprint (SHA-256)')}: $fingerprint"),
  ];
}
