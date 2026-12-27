// The Companion's window when the app runs without being installed: the
// program .exe, the portable zip, the app from the dmg, the Linux tar.gz
// (src/onboard/mod.rs InstallOffer). A notice above each page of its home
// says that support reaches this computer only while the window is open,
// with Install where this program can install itself (Windows), Open where
// the app is installed on this computer already, and how to install it on a
// Mac. After Install the installed app's window says once that it is
// installed.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';

/// The local option Install sets for the installed app's window
/// (src/onboard/mod.rs OPTION_JUST_INSTALLED).
const kOptionJustInstalled = 'nd-companion-just-installed';

/// The notice for [offer]; nothing for [CompanionInstall.none].
class CompanionInstallNotice extends StatelessWidget {
  const CompanionInstallNotice({
    super.key,
    required this.offer,
    this.installing = false,
    this.notInstalled = '',
    this.onInstall,
    this.onOpen,
  });

  final CompanionInstall offer;

  /// Why the last Install installed nothing, in place of the offer's text.
  final String notInstalled;

  /// Install runs: the button waits.
  final bool installing;

  /// Install: the core installs this program (onboarding installCompanion).
  final VoidCallback? onInstall;

  /// Open: starts the installed app.
  final VoidCallback? onOpen;

  @override
  Widget build(BuildContext context) {
    final Widget notice;
    switch (offer) {
      case CompanionInstall.none:
        return const SizedBox.shrink();
      case CompanionInstall.install:
        notice = NdNotice(
          tone: NdTone.warning,
          text: notInstalled.isEmpty
              ? tr('nd-rcv-install-offer')
              : notInstalled,
          action: NdButton(
            key: const ValueKey('rcv-install'),
            label: tr('Install'),
            size: NdButtonSize.sm,
            leading: installing ? const NdSpinner() : null,
            onPressed: installing ? null : onInstall,
          ),
        );
        break;
      case CompanionInstall.openInstalled:
        notice = NdNotice(
          tone: NdTone.info,
          text: tr('nd-rcv-install-open'),
          action: NdButton(
            key: const ValueKey('rcv-open-installed'),
            label: tr('Open'),
            size: NdButtonSize.sm,
            onPressed: onOpen,
          ),
        );
        break;
      case CompanionInstall.moveToApplications:
        notice = NdNotice(
            tone: NdTone.warning, text: tr('nd-rcv-install-move'));
        break;
      case CompanionInstall.whileOpen:
        notice = NdNotice(
            tone: NdTone.info, text: tr('nd-rcv-install-while-open'));
        break;
    }
    return Padding(
      key: const ValueKey('rcv-install-notice'),
      padding: const EdgeInsets.fromLTRB(16, 12, 16, 0),
      child: notice,
    );
  }
}

/// The installed app's window right after Install: says once that support
/// now reaches this computer also when the window is closed. [onClose]
/// clears [kOptionJustInstalled].
class CompanionInstalledNotice extends StatefulWidget {
  const CompanionInstalledNotice({super.key, required this.onClose});

  final VoidCallback onClose;

  @override
  State<CompanionInstalledNotice> createState() =>
      _CompanionInstalledNoticeState();
}

class _CompanionInstalledNoticeState extends State<CompanionInstalledNotice> {
  bool _closed = false;

  @override
  Widget build(BuildContext context) {
    if (_closed) return const SizedBox.shrink();
    return Padding(
      key: const ValueKey('rcv-installed-notice'),
      padding: const EdgeInsets.fromLTRB(16, 12, 16, 0),
      child: NdNotice(
        tone: NdTone.good,
        text: tr('nd-rcv-installed'),
        action: NdButton(
          key: const ValueKey('rcv-installed-close'),
          label: tr('Close'),
          size: NdButtonSize.sm,
          onPressed: () {
            widget.onClose();
            setState(() => _closed = true);
          },
        ),
      ),
    );
  }
}

/// The notices above each page of the Companion's home, top to bottom:
/// the one after Install ([justInstalled]), the one about installing from
/// the core's state, then [more] (macOS: its permissions and its background
/// service).
class CompanionNotices extends StatefulWidget {
  const CompanionNotices({
    super.key,
    required this.onboarding,
    this.justInstalled = false,
    this.onInstalledSeen,
    this.onOpen,
    this.more = const [],
  });

  final OnboardingService onboarding;
  final bool justInstalled;
  final VoidCallback? onInstalledSeen;
  final VoidCallback? onOpen;
  final List<Widget> more;

  @override
  State<CompanionNotices> createState() => _CompanionNoticesState();
}

class _CompanionNoticesState extends State<CompanionNotices> {
  @override
  Widget build(BuildContext context) {
    return StreamBuilder<OnboardingState>(
      stream: widget.onboarding.states,
      initialData: widget.onboarding.current,
      builder: (context, snap) {
        final s = snap.data ?? widget.onboarding.current;
        return Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          mainAxisSize: MainAxisSize.min,
          children: [
            if (widget.justInstalled)
              CompanionInstalledNotice(
                  onClose: widget.onInstalledSeen ?? () {}),
            CompanionInstallNotice(
              offer: s.companionInstall,
              installing: s.companionInstalling,
              notInstalled: s.companionNotInstalled,
              onInstall: widget.onboarding.installCompanion,
              onOpen: widget.onOpen,
            ),
            ...widget.more,
          ],
        );
      },
    );
  }
}

/// A permission macOS has to give the app before support can see or use
/// this Mac: the next one [missing] names, with a button that opens System
/// Settings ([ask]). It looks again every [poll] while one is missing, as
/// the person switches it on in System Settings.
class CompanionPermissionNotice<P extends Object> extends StatefulWidget {
  const CompanionPermissionNotice({
    super.key,
    required this.missing,
    required this.textOf,
    required this.action,
    required this.ask,
    this.poll = const Duration(seconds: 2),
  });

  final P? Function() missing;
  final String Function(P permission) textOf;
  final String action;
  final void Function(P permission) ask;
  final Duration poll;

  @override
  State<CompanionPermissionNotice<P>> createState() =>
      _CompanionPermissionNoticeState<P>();
}

class _CompanionPermissionNoticeState<P extends Object>
    extends State<CompanionPermissionNotice<P>> {
  late P? _missing = widget.missing();
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    _watch();
  }

  void _watch() {
    _timer?.cancel();
    if (_missing == null) return;
    _timer = Timer.periodic(widget.poll, (_) {
      final now = widget.missing();
      if (now != _missing && mounted) setState(() => _missing = now);
      if (now == null) _timer?.cancel();
    });
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final missing = _missing;
    if (missing == null) return const SizedBox.shrink();
    return Padding(
      key: const ValueKey('rcv-permission-notice'),
      padding: const EdgeInsets.fromLTRB(16, 12, 16, 0),
      child: NdNotice(
        tone: NdTone.warning,
        text: widget.textOf(missing),
        action: NdButton(
          label: widget.action,
          size: NdButtonSize.sm,
          onPressed: () => widget.ask(missing),
        ),
      ),
    );
  }
}
