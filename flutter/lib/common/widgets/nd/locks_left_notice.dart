// The install of the service left the password and other locked settings of
// this person's profile behind. The service writes the option (src/ipc.rs
// OPTION_LOCKS_LEFT); the notice stays until somebody closes it.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';

/// The option the service writes.
const kOptionNdLocksLeft = 'nd-locks-left';

/// The language key of the notice for the option's value; null without one.
/// "2fa" names two-factor authentication too.
String? locksLeftKey(String value) => switch (value) {
      '' => null,
      '2fa' => 'nd-install-locks-2fa-left',
      _ => 'nd-install-locks-left',
    };

class LocksLeftNotice extends StatefulWidget {
  const LocksLeftNotice({
    super.key,
    required this.read,
    required this.onClose,
    required this.translate,
    this.poll = const Duration(seconds: 5),
    this.padding = EdgeInsets.zero,
  });

  /// Reads the option's value.
  final String Function() read;

  /// Clears it.
  final Future<void> Function() onClose;
  final String Function(String) translate;

  /// How often the notice reads the option again.
  final Duration poll;
  final EdgeInsets padding;

  @override
  State<LocksLeftNotice> createState() => _LocksLeftNoticeState();
}

class _LocksLeftNoticeState extends State<LocksLeftNotice> {
  late String _value = widget.read();
  late final Timer _timer;

  void _read() {
    final value = widget.read();
    if (value != _value && mounted) setState(() => _value = value);
  }

  @override
  void initState() {
    super.initState();
    _timer = Timer.periodic(widget.poll, (_) => _read());
  }

  @override
  void dispose() {
    _timer.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final key = locksLeftKey(_value);
    if (key == null) return const SizedBox.shrink();
    return Padding(
      padding: widget.padding,
      child: NdNotice(
        tone: NdTone.warning,
        text: widget.translate(key),
        action: NdIconButton(
          icon: NdIcons.close,
          tooltip: widget.translate('Close'),
          onPressed: () async {
            await widget.onClose();
            _read();
          },
        ),
      ),
    );
  }
}
