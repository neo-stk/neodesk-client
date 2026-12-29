// Setting the Companion up: a Companion without a server (the download
// from the release page, started without a config) opens on one task, the
// invite of the person's support team, then shows the join and its end.
// The home window with Get help, Messages and My tickets comes after it.
// There is no hand setup here: the Companion has no settings.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/onboarding/docs_server.dart';
import 'package:flutter_hbb/onboarding/first_start_view.dart'
    show
        JoinGuard,
        joinLinkFor,
        notAServerKey,
        onboardingErrorText,
        retryFieldsFor;
import 'package:flutter_hbb/onboarding/joining_view.dart'
    show joinFailedNext, joinFailedNotice;
import 'package:flutter_hbb/onboarding/onboarding_flow.dart'
    show guardServerChange, onboardingShowsInPlaceOfHome;
import 'package:flutter_hbb/onboarding/onboarding_service.dart';

/// The widest the setup's column gets; the window is narrower by default.
const kCompanionSetupColumn = 480.0;

/// Shows the setup while the Companion has no server and while it joins
/// one, [child] otherwise.
class CompanionSetup extends StatefulWidget {
  const CompanionSetup({
    super.key,
    required this.service,
    required this.child,
    this.logo,
    this.onJoined,
    this.onAllow,
    this.guardJoin = guardServerChange,
  });

  final OnboardingService service;

  /// What a join from Try another code goes through first.
  final JoinGuard guardJoin;

  /// The window once the Companion has a server: its home and sessions.
  final Widget child;

  /// The server's logo from the branding, when it has one.
  final Widget? logo;

  /// The join went through: the home's pages can load from the server.
  final VoidCallback? onJoined;

  /// Asks for an administrator, who allows the server on this computer.
  final Future<void> Function()? onAllow;

  @override
  State<CompanionSetup> createState() => _CompanionSetupState();
}

class _CompanionSetupState extends State<CompanionSetup> {
  StreamSubscription<OnboardingState>? _sub;
  late OnboardingState _state = widget.service.current;

  /// The setup ran in this window, so its end shows before the home does.
  late bool _open = _settingUp(_state.phase);

  /// Try another code after a failed join: the form again.
  bool _retry = false;

  /// The join started from the home: the computer has a server already and
  /// keeps it when the join fails, so the setup can be left.
  bool _hasHome = false;

  static bool _settingUp(OnboardingPhase phase) =>
      phase == OnboardingPhase.notSetUp ||
      phase == OnboardingPhase.joining ||
      phase == OnboardingPhase.joinFailed;

  @override
  void initState() {
    super.initState();
    _sub = widget.service.states.listen(_onState);
  }

  @override
  void dispose() {
    _sub?.cancel();
    super.dispose();
  }

  void _onState(OnboardingState s) {
    if (!mounted) return;
    final before = _state.phase;
    setState(() {
      _state = s;
      if (s.phase == OnboardingPhase.joining && !_settingUp(before)) {
        _hasHome = true;
      }
      if (_settingUp(s.phase)) _open = true;
      if (s.phase == OnboardingPhase.joining ||
          s.phase == OnboardingPhase.joinFailed) {
        _retry = false;
      }
    });
    if ((s.accentHex ?? '').isNotEmpty) {
      BrandingModel.current.accentColor.value = s.accentHex!;
    }
    if (s.phase == OnboardingPhase.joined &&
        before != OnboardingPhase.joined &&
        _open) {
      widget.onJoined?.call();
    }
  }

  void _done() {
    widget.service.dismissJoined();
    setState(() => _open = false);
  }

  /// Back to the home after a failed join.
  void _leave() {
    setState(() => _open = _retry = _hasHome = false);
    widget.service.dismissFailedJoin();
  }

  @override
  Widget build(BuildContext context) {
    final s = _state;
    if (!onboardingShowsInPlaceOfHome(s, _open)) return widget.child;
    final Widget page;
    if (_retry || s.phase == OnboardingPhase.notSetUp) {
      // Try another code keeps the code to change and its server.
      final retry = _retry ? retryFieldsFor(s.link) : null;
      page = _SetupForm(
          key: const ValueKey('rcv-setup-form'),
          service: widget.service,
          initialCode: retry?.code,
          initialServer: retry?.server,
          guardJoin: _retry ? widget.guardJoin : null,
          onLeave: _hasHome ? _leave : null);
    } else {
      page = _SetupJoin(
        key: const ValueKey('rcv-setup-join'),
        state: s,
        logo: widget.logo,
        onAllow: widget.onAllow,
        onDone: _done,
        onTryAnother: () => setState(() => _retry = true),
        onTryAgain: (s.link ?? '').isEmpty
            ? null
            : () => widget.service.redeemJoin(s.link!),
        onLeave: _hasHome ? _leave : null,
      );
    }
    return ColoredBox(
      color: context.nd.bg,
      child: Align(
        alignment: Alignment.topCenter,
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: kCompanionSetupColumn),
          child: SingleChildScrollView(
            padding: const EdgeInsets.fromLTRB(24, 28, 24, 24),
            child: page,
          ),
        ),
      ),
    );
  }
}

TextStyle _titleStyle(BuildContext context) =>
    context.ndText.titleMd.copyWith(fontSize: 26, height: 32 / 26);

TextStyle _leadStyle(BuildContext context) => context.ndText.body
    .copyWith(fontSize: 15, height: 22 / 15, color: context.nd.text);

/// The invite: a link, or a code with the server's address under it.
class _SetupForm extends StatefulWidget {
  const _SetupForm(
      {super.key,
      required this.service,
      this.initialCode,
      this.initialServer,
      this.guardJoin,
      this.onLeave});
  final OnboardingService service;

  /// Runs a join through what has to come first; null joins at once.
  final JoinGuard? guardJoin;

  /// Leaves the form; null where the computer has no server yet.
  final VoidCallback? onLeave;

  /// What Try another code puts back: the code, selected so typing
  /// replaces it, and its server.
  final String? initialCode;
  final String? initialServer;

  @override
  State<_SetupForm> createState() => _SetupFormState();
}

class _SetupFormState extends State<_SetupForm> {
  late final _input = TextEditingController(text: widget.initialCode);
  late final _server = TextEditingController(text: widget.initialServer);
  final _inputFocus = FocusNode();
  final _serverFocus = FocusNode();
  StreamSubscription<OnboardingState>? _sub;
  OnboardingError? _error;
  String? _errorServer;

  /// The invite names the docs' example server.
  bool _docsInvite = false;

  /// The translation key of what is wrong with the server field.
  String? _serverError;

  /// The console on plain HTTP the warning names, null while none shows.
  /// Continue anyway joins this one only.
  String? _insecureHost;
  bool _busy = false;

  InviteInput get _parsed => InviteInput.parse(_input.text);

  @override
  void initState() {
    super.initState();
    final s = widget.service.current;
    if (s.phase == OnboardingPhase.notSetUp && s.errorKind != null) {
      _error = s.errorKind;
      _errorServer = s.server;
    }
    _sub = widget.service.states.listen((s) {
      if (!mounted) return;
      setState(() {
        _busy = false;
        if (s.phase == OnboardingPhase.notSetUp) {
          _error = s.errorKind;
          _errorServer = s.server;
        }
      });
    });
    _input.selection =
        TextSelection(baseOffset: 0, extentOffset: _input.text.length);
    WidgetsBinding.instance
        .addPostFrameCallback((_) => _inputFocus.requestFocus());
  }

  @override
  void dispose() {
    _sub?.cancel();
    _input.dispose();
    _server.dispose();
    _inputFocus.dispose();
    _serverFocus.dispose();
    super.dispose();
  }

  bool get _canContinue {
    final p = _parsed;
    if (_busy || p.kind == InviteKind.empty) return false;
    if (p.needsServer && _server.text.trim().isEmpty) return false;
    return true;
  }

  Future<void> _paste() async {
    final data = await Clipboard.getData(Clipboard.kTextPlain);
    final text = data?.text?.trim() ?? '';
    if (text.isEmpty) return;
    _input.text = text;
    _input.selection = TextSelection.collapsed(offset: text.length);
    setState(() {
      _error = null;
      _docsInvite = false;
      _insecureHost = null;
    });
  }

  /// [insecureOk] is the console on plain HTTP the person agreed to.
  Future<void> _submit({String? insecureOk}) async {
    if (!_canContinue) return;
    final p = _parsed;
    if (p.kind == InviteKind.invalid) {
      setState(() => _error = OnboardingError.notAnInvite);
      return;
    }
    if (!p.needsServer && isDocsExampleServer(_input.text)) {
      setState(() => _docsInvite = true);
      return;
    }
    if (p.needsServer && isDocsExampleServer(_server.text)) {
      setState(() => _serverError = docsExampleServerKey);
      return;
    }
    // A bare code goes to the server typed next to it: that address says
    // whether the join is plain HTTP.
    final link = p.needsServer
        ? joinLinkFor(_server.text, p.displayCode ?? '')
        : _input.text.trim();
    final target = InviteInput.parse(link);
    // An address only the client core could read would be joined unchecked
    if (p.needsServer && target.kind != InviteKind.joinLink) {
      setState(() => _serverError = notAServerKey);
      return;
    }
    if (target.isPlainHttp && insecureOk != target.host) {
      setState(() => _insecureHost = target.host);
      return;
    }
    Future<void> go() async {
      if (!mounted) return;
      setState(() {
        _busy = true;
        _error = null;
        _insecureHost = null;
      });
      if (p.kind == InviteKind.supportLink) {
        await widget.service.redeemSupport(link);
      } else {
        await widget.service.redeemJoin(link);
      }
      if (mounted) setState(() => _busy = false);
    }

    final guard = widget.guardJoin;
    if (guard != null && p.kind != InviteKind.supportLink) {
      await guard(target.host ?? '', go);
    } else {
      await go();
    }
  }

  @override
  Widget build(BuildContext context) {
    final p = _parsed;
    final errorText = _docsInvite
        ? tr(docsExampleServerKey)
        : (_error == null ? null : onboardingErrorText(_error!, _errorServer));
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      mainAxisSize: MainAxisSize.min,
      children: [
        Semantics(
          header: true,
          child: Text(tr('nd-rcv-setup-title'), style: _titleStyle(context)),
        ),
        const SizedBox(height: 12),
        Text(tr('nd-rcv-setup-lead'), style: _leadStyle(context)),
        const SizedBox(height: 24),
        NdField(
          key: const ValueKey('rcv-setup-invite'),
          label: tr('nd-invite-field'),
          controller: _input,
          focusNode: _inputFocus,
          large: true,
          mono: true,
          hint: tr('nd-invite-hint'),
          error: errorText,
          onChanged: (_) => setState(() {
            _error = null;
            _docsInvite = false;
            _insecureHost = null;
          }),
          onSubmitted: (_) {
            if (p.needsServer && _server.text.trim().isEmpty) {
              _serverFocus.requestFocus();
            } else {
              _submit();
            }
          },
          trailing: NdButton(
              label: translate('Paste'),
              size: NdButtonSize.sm,
              onPressed: _busy ? null : _paste),
        ),
        if (p.needsServer) ...[
          const SizedBox(height: 20),
          NdField(
            key: const ValueKey('rcv-setup-server'),
            label: tr('nd-invite-server-field'),
            controller: _server,
            focusNode: _serverFocus,
            large: true,
            hint: tr('nd-invite-server-hint'),
            error: _serverError == null ? null : tr(_serverError!),
            onChanged: (_) => setState(() {
              _serverError = null;
              _insecureHost = null;
            }),
            onSubmitted: (_) => _submit(),
          ),
        ],
        const SizedBox(height: 20),
        if (_insecureHost != null) ...[
          NdNotice(
            tone: NdTone.warning,
            text: tr('nd-invite-insecure', [_insecureHost]),
          ),
          const SizedBox(height: 16),
          NdButton(
              key: const ValueKey('rcv-setup-anyway'),
              label: tr('nd-continue-anyway'),
              size: NdButtonSize.lg,
              block: true,
              onPressed: () => _submit(insecureOk: _insecureHost)),
          const SizedBox(height: 8),
          NdButton(
              label: translate('Cancel'),
              size: NdButtonSize.lg,
              block: true,
              kind: NdButtonKind.ghost,
              onPressed: () => setState(() => _insecureHost = null)),
        ] else ...[
          NdButton.primary(
            key: const ValueKey('rcv-setup-continue'),
            label: translate('Continue'),
            size: NdButtonSize.lg,
            block: true,
            onPressed: _canContinue ? () => _submit() : null,
          ),
          if (widget.onLeave != null) _LeaveButton(widget.onLeave!),
        ],
      ],
    );
  }
}

/// What the server may do on this computer and what an administrator has to
/// allow first, with Allow, which asks for one. Goes once the server is allowed.
class CompanionWaits extends StatefulWidget {
  const CompanionWaits({super.key, this.onAllow, this.asLink = false});
  final Future<void> Function()? onAllow;

  /// Allow as a link: on Get help it comes after what people open that for.
  final bool asLink;

  @override
  State<CompanionWaits> createState() => _CompanionWaitsState();
}

class _CompanionWaitsState extends State<CompanionWaits> {
  bool _asking = false;

  Future<void> _ask() async {
    setState(() => _asking = true);
    try {
      await widget.onAllow!();
    } finally {
      if (mounted) setState(() => _asking = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    const allow = ValueKey('rcv-waits-allow');
    final onPressed = _asking || widget.onAllow == null ? null : _ask;
    return Column(
      key: const ValueKey('rcv-waits'),
      crossAxisAlignment: CrossAxisAlignment.start,
      mainAxisSize: MainAxisSize.min,
      children: [
        Text(tr('nd-rcv-waits'),
            style: context.ndText.body.copyWith(color: context.nd.textMuted)),
        const SizedBox(height: 8),
        widget.asLink
            ? NdButton.link(
                key: allow, label: tr('nd-allow'), onPressed: onPressed)
            : NdButton(
                key: allow, label: tr('nd-allow'), onPressed: onPressed),
      ],
    );
  }
}

/// Cancel under the buttons of a setup that can be left.
class _LeaveButton extends StatelessWidget {
  const _LeaveButton(this.onLeave);
  final VoidCallback onLeave;

  @override
  Widget build(BuildContext context) => Padding(
        padding: const EdgeInsets.only(top: 8),
        child: NdButton(
            key: const ValueKey('rcv-setup-leave'),
            label: translate('Cancel'),
            size: NdButtonSize.lg,
            block: true,
            kind: NdButtonKind.ghost,
            onPressed: onLeave),
      );
}

/// The join: its steps, then that the computer is connected, or why not.
class _SetupJoin extends StatelessWidget {
  const _SetupJoin({
    super.key,
    required this.state,
    required this.onDone,
    required this.onTryAnother,
    this.onTryAgain,
    this.onLeave,
    this.onAllow,
    this.logo,
  });

  final OnboardingState state;
  final Future<void> Function()? onAllow;
  final VoidCallback onDone;
  final VoidCallback onTryAnother;

  /// Redeems the same invite again (a refusal or a server that didn't
  /// answer leaves it unused).
  final VoidCallback? onTryAgain;

  /// Leaves a failed join; null where the computer has no server yet.
  final VoidCallback? onLeave;
  final Widget? logo;

  String get _company {
    final c = (state.company ?? '').trim();
    return c.isNotEmpty ? c : (state.server ?? '');
  }

  String _failedLead(OnboardingError kind) => switch (kind) {
        OnboardingError.usedUp => tr('nd-join-failed-lead-used'),
        OnboardingError.expired => tr('nd-join-failed-lead-expired'),
        OnboardingError.unreachable => tr('nd-join-failed-lead-unreachable'),
        OnboardingError.tooManyTries => tr('nd-invite-error-too-many'),
        OnboardingError.refused => tr('nd-join-failed-lead-refused'),
        _ => tr('nd-join-failed-lead-other'),
      };

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    final title = _titleStyle(context);
    final lead = _leadStyle(context);
    final children = <Widget>[];
    final company = (state.company ?? '').trim();
    if (company.isNotEmpty && state.phase != OnboardingPhase.joinFailed) {
      children.addAll([
        Row(children: [
          if (logo != null) ...[
            SizedBox(width: 26, height: 26, child: logo),
            const SizedBox(width: 10),
          ],
          Flexible(
            child: Text(company,
                overflow: TextOverflow.ellipsis,
                style: t.heading.copyWith(fontSize: 18, height: 1)),
          ),
        ]),
        const SizedBox(height: 24),
      ]);
    }
    switch (state.phase) {
      case OnboardingPhase.joined:
        // No ID here: the Companion shows none anywhere
        final facts = [
          if ((state.deviceName ?? '').isNotEmpty)
            NdFact(tr('nd-fact-name'), state.deviceName!),
          if ((state.folder ?? '').isNotEmpty)
            NdFact(tr('nd-fact-folder'), state.folder!),
          if ((state.server ?? '').isNotEmpty)
            NdFact(tr('nd-fact-server'), state.server!),
        ];
        children.addAll([
          Semantics(
            header: true,
            child: Text(tr('nd-join-done-title', [_company]), style: title),
          ),
          const SizedBox(height: 12),
          Text(tr('nd-rcv-setup-done-lead', [_company]),
              key: const ValueKey('rcv-setup-done-lead'), style: lead),
          const SizedBox(height: 24),
          if (facts.isNotEmpty) ...[
            NdFacts(facts: facts),
            const SizedBox(height: 24),
          ],
          if (state.waitsForAdministrator) ...[
            CompanionWaits(onAllow: onAllow),
            const SizedBox(height: 24),
          ],
          NdButton.primary(
              key: const ValueKey('rcv-setup-done'),
              label: tr('nd-done'),
              size: NdButtonSize.lg,
              block: true,
              onPressed: onDone),
        ]);
        break;
      case OnboardingPhase.joinFailed:
        final kind = state.errorKind ?? OnboardingError.other;
        final tryAgain = kind.inviteStillWorks ? onTryAgain : null;
        children.addAll([
          Semantics(
            header: true,
            child: Text(tr('nd-join-failed-title'), style: title),
          ),
          const SizedBox(height: 12),
          if (!kind.onThisComputer) ...[
            Text(_failedLead(kind), style: lead),
            const SizedBox(height: 20),
          ],
          NdNotice(tone: NdTone.danger, text: joinFailedNotice(state)),
          const SizedBox(height: 20),
          if (joinFailedNext(state) case final next?) ...[
            Text(next, style: lead),
            const SizedBox(height: 24),
          ],
          if (tryAgain != null) ...[
            NdButton.primary(
                key: const ValueKey('rcv-setup-try-again'),
                label: tr('nd-try-again'),
                size: NdButtonSize.lg,
                block: true,
                onPressed: tryAgain),
            const SizedBox(height: 8),
            NdButton(
                key: const ValueKey('rcv-setup-try-another'),
                label: tr('nd-try-another-code'),
                size: NdButtonSize.lg,
                block: true,
                onPressed: onTryAnother),
          ] else
            NdButton.primary(
                key: const ValueKey('rcv-setup-try-another'),
                label: tr('nd-try-another-code'),
                size: NdButtonSize.lg,
                block: true,
                onPressed: onTryAnother),
          if (onLeave != null) _LeaveButton(onLeave!),
        ]);
        break;
      default:
        final step = state.joinStep.clamp(0, 3);
        NdStepState st(int i) => step > i
            ? NdStepState.done
            : (step == i ? NdStepState.running : NdStepState.todo);
        children.addAll([
          Semantics(
            header: true,
            child: Text(tr('nd-join-progress-title', [_company]), style: title),
          ),
          const SizedBox(height: 20),
          NdStepRow(
              state: st(0),
              text: step > 0
                  ? tr('nd-join-step-checked')
                  : tr('nd-join-step-checking')),
          NdStepRow(
              state: st(1),
              text: tr('nd-join-step-settings', [state.server ?? ''])),
          NdStepRow(state: st(2), text: tr('nd-join-step-adding', [_company])),
          const SizedBox(height: 20),
          Text(tr('nd-join-progress-hint'), style: t.small),
        ]);
    }
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      mainAxisSize: MainAxisSize.min,
      children: children,
    );
  }
}
