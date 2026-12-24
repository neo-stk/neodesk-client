// The installed Companion on macOS without its background service (the
// LaunchDaemon and LaunchAgent): a notice above the home window's page with
// Install, which asks for an administrator's password. With the service
// support can connect when nobody is signed in, and the Companion updates
// itself from its server (neodeskapp/neodesk#280).

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';

class CompanionServiceNotice extends StatefulWidget {
  const CompanionServiceNotice({
    super.key,
    required this.text,
    required this.action,
    required this.installed,
    required this.install,
    this.poll = const Duration(seconds: 2),
    this.pollFor = const Duration(minutes: 3),
    this.recheck = const Duration(seconds: 5),
  });

  final String text;

  /// The button's label.
  final String action;

  /// Whether the service of this app is installed.
  final bool Function() installed;

  /// Starts the install, which macOS asks the password for.
  final VoidCallback install;

  /// How often the notice looks again after Install, and for how long: the
  /// install runs in the background once the person typed the password.
  final Duration poll;
  final Duration pollFor;

  /// How often the notice looks on its own: a computer that joins its
  /// server while the window is open needs it only then.
  final Duration recheck;

  @override
  State<CompanionServiceNotice> createState() => _CompanionServiceNoticeState();
}

class _CompanionServiceNoticeState extends State<CompanionServiceNotice> {
  late bool _installed = widget.installed();
  Timer? _timer;
  late final Timer _watch;

  @override
  void initState() {
    super.initState();
    _watch = Timer.periodic(widget.recheck, (_) {
      final now = widget.installed();
      if (now != _installed && mounted) setState(() => _installed = now);
    });
  }

  @override
  void dispose() {
    _watch.cancel();
    _timer?.cancel();
    super.dispose();
  }

  void _install() {
    widget.install();
    _timer?.cancel();
    final until = DateTime.now().add(widget.pollFor);
    _timer = Timer.periodic(widget.poll, (t) {
      final now = widget.installed();
      if (now || DateTime.now().isAfter(until)) t.cancel();
      if (now && mounted) setState(() => _installed = true);
    });
  }

  @override
  Widget build(BuildContext context) {
    if (_installed) return const SizedBox.shrink();
    return Padding(
      padding: const EdgeInsets.fromLTRB(16, 12, 16, 0),
      child: NdNotice(
        tone: NdTone.warning,
        text: widget.text,
        action: NdButton(
            label: widget.action, size: NdButtonSize.sm, onPressed: _install),
      ),
    );
  }
}
