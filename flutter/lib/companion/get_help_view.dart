// Get help in the Companion's home window: the person enters the code or
// the link their support person gave them, and quick support starts with it
// in a window of its own (src/onboard/mod.rs redeem_support), the same as
// the link from the console's quick support. During the session the
// connection window is the bar at the top of the screen (step 1).
//
// Under the title one line says whether the company's support may connect
// without asking, and when (A279); there is no switch for it here, the
// admin decides in the policy.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/onboarding/first_start_view.dart'
    show onboardingErrorText;
import 'package:flutter_hbb/onboarding/docs_server.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_hbb/common/nd_format.dart';

import 'companion_home.dart' show companionPagePadding;
import 'companion_setup.dart' show CompanionWaits;

const _days = ['mon', 'tue', 'wed', 'thu', 'fri', 'sat', 'sun'];

// Written out so the language key check finds every key.
const _dayNames = [
  'nd-day-mon',
  'nd-day-tue',
  'nd-day-wed',
  'nd-day-thu',
  'nd-day-fri',
  'nd-day-sat',
  'nd-day-sun',
];

/// The days of a schedule as the home window says them: a run of three or
/// more days as "Mon to Fri", anything else listed ("Mon, Wed").
String unattendedDaysText(List<String> days) {
  final picked = [
    for (var i = 0; i < _days.length; i++)
      if (days.contains(_days[i])) i
  ];
  String name(int i) => tr(_dayNames[i]);
  if (picked.length >= 3 && picked.last - picked.first == picked.length - 1) {
    return tr('nd-rcv-range', [name(picked.first), name(picked.last)]);
  }
  return picked.map(name).join(', ');
}

/// The line under Get help (A279): "Your company's support can connect to
/// this computer without asking you, Mon to Fri 8:00 to 18:00."
String unattendedLineText(UnattendedAccess access) {
  final schedule = access.schedule;
  if (schedule == null) return tr('nd-rcv-unattended');
  final days = unattendedDaysText(schedule.days);
  final when = schedule.allDay
      ? days
      : '$days ${tr('nd-rcv-range', [
              NdFormat.wallClock(schedule.start),
              NdFormat.wallClock(schedule.end)
            ])}';
  return tr('nd-rcv-unattended-when', [when]);
}

/// What this computer tells its server about how it is used, while the
/// policy (or whoever set the Companion up) has it on.
typedef SharedUse = ({bool idle, bool apps});

/// The line that says so, null when it shares neither. The Companion has no
/// settings page, so this is where the person learns of it.
String? sharedUseText(SharedUse use) {
  final parts = [
    if (use.idle) tr('nd-rcv-shares-idle'),
    if (use.apps) tr('nd-rcv-shares-apps'),
  ];
  return parts.isEmpty ? null : parts.join(' ');
}

/// The lead under Get help. With the unattended access line under it, the
/// lead leaves out "They can see your screen only after you allow it",
/// which that line contradicts.
String getHelpLeadText(String company, {required bool unattended}) {
  final c = company.trim();
  if (unattended) {
    return c.isNotEmpty
        ? tr('nd-rcv-help-lead-short', [c])
        : tr('nd-rcv-help-lead-short-nocompany');
  }
  return c.isNotEmpty
      ? tr('nd-rcv-help-lead', [c])
      : tr('nd-rcv-help-lead-nocompany');
}

class GetHelpView extends StatefulWidget {
  const GetHelpView({
    super.key,
    required this.service,
    required this.onMessages,
    this.onAllow,
    this.company = '',
    this.sharedUse,
    this.poll = const Duration(seconds: 5),
  });

  final OnboardingService service;

  /// Opens Messages.
  final VoidCallback onMessages;

  /// See [CompanionWaits].
  final Future<void> Function()? onAllow;
  final String company;

  /// Reads what the computer shares; null says nothing about it.
  final SharedUse Function()? sharedUse;

  /// How often [sharedUse] is read again.
  final Duration poll;

  @override
  State<GetHelpView> createState() => _GetHelpViewState();
}

class _GetHelpViewState extends State<GetHelpView> {
  final _input = TextEditingController();
  StreamSubscription<OnboardingState>? _sub;
  String? _error;
  bool _started = false;
  Timer? _startedTimer;
  UnattendedAccess? _unattended;
  late SharedUse? _use = widget.sharedUse?.call();
  Timer? _useTimer;
  bool _waits = false;

  @override
  void initState() {
    super.initState();
    _unattended = widget.service.current.unattended;
    if (widget.sharedUse != null) {
      _useTimer = Timer.periodic(widget.poll, (_) {
        final use = widget.sharedUse?.call();
        if (use != _use && mounted) setState(() => _use = use);
      });
    }
    _waits = widget.service.current.waitsForAdministrator;
    _input.addListener(() {
      if (_error != null) setState(() => _error = null);
      setState(() {});
    });
    _sub = widget.service.states.listen((s) {
      if (!mounted) return;
      if (s.unattended != _unattended) {
        setState(() => _unattended = s.unattended);
      }
      if (s.waitsForAdministrator != _waits) {
        setState(() => _waits = s.waitsForAdministrator);
      }
      if (!_started) return;
      final kind = s.errorKind;
      if (kind == null && (s.error ?? '').isEmpty) return;
      setState(() {
        _started = false;
        _error = kind != null && kind != OnboardingError.other
            ? onboardingErrorText(kind, s.server)
            : ((s.error ?? '').isNotEmpty
                ? s.error
                : onboardingErrorText(OnboardingError.other, s.server));
      });
    });
  }

  @override
  void dispose() {
    _useTimer?.cancel();
    _sub?.cancel();
    _startedTimer?.cancel();
    _input.dispose();
    super.dispose();
  }

  Future<void> _start() async {
    final text = _input.text.trim();
    final p = InviteInput.parse(text);
    if (p.kind != InviteKind.code && p.kind != InviteKind.supportLink) {
      setState(() => _error = tr('nd-invite-error-not-invite'));
      return;
    }
    if (p.kind == InviteKind.supportLink && isDocsExampleServer(text)) {
      setState(() => _error = tr(docsExampleServerKey));
      return;
    }
    setState(() {
      _error = null;
      _started = true;
    });
    await widget.service.redeemSupport(text);
    // The quick support window takes over; the line goes after a while
    _startedTimer?.cancel();
    _startedTimer = Timer(const Duration(seconds: 20), () {
      if (mounted) setState(() => _started = false);
    });
  }

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    final company = widget.company.trim();
    final use = _use;
    final shared = use == null ? null : sharedUseText(use);
    final lead = t.body.copyWith(fontSize: 15, height: 22 / 15, color: c.text);
    return SingleChildScrollView(
      padding: companionPagePadding(context),
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 520),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Semantics(
              header: true,
              child: Text(tr('nd-rcv-help-title'),
                  style: t.titleMd.copyWith(fontSize: 26, height: 32 / 26)),
            ),
            const SizedBox(height: 12),
            Text(getHelpLeadText(company, unattended: _unattended != null),
                key: const ValueKey('rcv-help-lead'), style: lead),
            if (_unattended != null) ...[
              const SizedBox(height: 12),
              Text(unattendedLineText(_unattended!),
                  key: const ValueKey('rcv-help-unattended'),
                  style: t.body.copyWith(color: c.textMuted)),
            ],
            if (shared != null) ...[
              const SizedBox(height: 12),
              Text(shared,
                  key: const ValueKey('rcv-help-shared'),
                  style: t.body.copyWith(color: c.textMuted)),
            ],
            const SizedBox(height: 24),
            NdField(
              key: const ValueKey('rcv-help-code'),
              label: tr('nd-rcv-help-field'),
              controller: _input,
              large: true,
              mono: true,
              placeholder: '7KQ4-M2XD',
              error: _error,
              onSubmitted: (_) => _start(),
            ),
            const SizedBox(height: 16),
            NdButton.primary(
              key: const ValueKey('rcv-help-start'),
              label: tr('nd-rcv-help-start'),
              size: NdButtonSize.lg,
              onPressed: _input.text.trim().isEmpty || _started ? null : _start,
            ),
            if (_started) ...[
              const SizedBox(height: 16),
              Row(children: [
                const NdSpinner(),
                const SizedBox(width: 12),
                Expanded(child: Text(tr('nd-rcv-help-starting'), style: lead)),
              ]),
            ],
            const SizedBox(height: 40),
            Container(height: 1, color: c.rule),
            const SizedBox(height: 20),
            Text(tr('nd-rcv-help-no-code'), style: lead),
            const SizedBox(height: 8),
            NdButton.link(
                label: tr('nd-rcv-help-write'), onPressed: widget.onMessages),
            if (_waits) ...[
              const SizedBox(height: 16),
              CompanionWaits(onAllow: widget.onAllow, asLink: true),
            ],
          ],
        ),
      ),
    );
  }
}
