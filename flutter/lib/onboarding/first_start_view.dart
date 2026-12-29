import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';

import 'docs_server.dart';
import 'onboarding_service.dart';

/// The sentence for an onboarding error. [server] fills "Can't reach ...".
String onboardingErrorText(OnboardingError kind, String? server) {
  switch (kind) {
    case OnboardingError.notAnInvite:
      return tr('nd-invite-error-not-invite');
    case OnboardingError.expired:
      return tr('nd-invite-error-expired');
    case OnboardingError.usedUp:
      return tr('nd-invite-error-used');
    case OnboardingError.unreachable:
      return tr('nd-invite-error-unreachable',
          [server ?? tr('nd-the-server')]);
    case OnboardingError.tooManyTries:
      return tr('nd-invite-error-too-many');
    case OnboardingError.insecureHttp:
      return tr('nd-invite-insecure', [server ?? '']);
    case OnboardingError.refused:
      return tr('nd-join-failed-lead-refused');
    case OnboardingError.noService:
      return tr('nd-home-status-no-service');
    case OnboardingError.noRights:
      return tr('nd-cm-elevate-failed');
    case OnboardingError.notSaved:
    case OnboardingError.other:
      return tr('nd-invite-error-other');
  }
}

/// The translation key for a server address no join link can be made of.
const notAServerKey = 'nd-home-support-setup-error-address';

/// The join link for a bare [code] and the [server] typed next to it. The
/// scheme and port stay as typed; a server without scheme gets https.
String joinLinkFor(String server, String code) {
  final typed = server.trim().replaceAll(RegExp(r'/+$'), '');
  final base = RegExp(r'^https?://', caseSensitive: false).hasMatch(typed)
      ? typed
      : 'https://$typed';
  return '$base/join/$code';
}

/// What a join of [typed] redeems: a link as it is, a bare code at the
/// [server] typed next to it. Null for a code without a server.
String? joinTextFor(String typed, String server) {
  final input = InviteInput.parse(typed);
  if (!input.needsServer) return typed.trim();
  if (server.trim().isEmpty) return null;
  return joinLinkFor(server, input.displayCode ?? '');
}

/// What the Join a server dialog hands to the join for [typed] with the
/// server address [server], when it prefilled [prefilled], the console of
/// the earlier join. A bare code with that address left as it was goes as
/// the bare code: the client sends it to that console, tries the console's
/// new port when the old one does not answer and keeps the address that
/// answered, as `--join CODE` does (L524). An address the person typed or
/// changed goes with the code as a link, to that address only.
String? joinRequestFor(String typed, String server, String prefilled) {
  final input = InviteInput.parse(typed);
  if (input.needsServer &&
      prefilled.trim().isNotEmpty &&
      server.trim() == prefilled.trim()) {
    return input.displayCode;
  }
  return joinTextFor(typed, server);
}

/// What Try another code puts back after the failed join of [link]: its
/// code, to change, and the server it went to, written as the server field
/// takes it (http:// only for a console on plain HTTP). Null for no link.
({String code, String server})? retryFieldsFor(String? link) {
  final input = InviteInput.parse(link ?? '');
  if (input.kind != InviteKind.joinLink || input.host == null) return null;
  return (
    code: input.displayCode ?? '',
    server: input.isPlainHttp ? 'http://${input.host}' : input.host!,
  );
}

/// Runs [join], a join to [host], through what has to come first, or not at
/// all (onboarding_flow.dart guardServerChange).
typedef JoinGuard = Future<void> Function(
    String host, Future<void> Function() join);

/// First start without a server: one task, paste the invite.
class FirstStartView extends StatefulWidget {
  const FirstStartView({
    super.key,
    required this.service,
    required this.onSetUpByHand,
    this.initialText,
    this.initialServer,
    this.guardJoin,
  });

  final OnboardingService service;
  final VoidCallback onSetUpByHand;
  final String? initialText;

  /// Runs a join to a server through what has to come first (Unlock on an
  /// installed computer that has another server); null joins at once.
  final JoinGuard? guardJoin;

  /// The server field's text, for a bare code in [initialText]. With it the
  /// code is selected and has the focus, so typing replaces it.
  final String? initialServer;

  @override
  State<FirstStartView> createState() => _FirstStartViewState();
}

class _FirstStartViewState extends State<FirstStartView> {
  late final _input = TextEditingController(text: widget.initialText);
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
    if (widget.initialServer != null) {
      _input.selection =
          TextSelection(baseOffset: 0, extentOffset: _input.text.length);
      WidgetsBinding.instance
          .addPostFrameCallback((_) => _inputFocus.requestFocus());
    }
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
    if (widget.initialText == null) {
      WidgetsBinding.instance
          .addPostFrameCallback((_) => _inputFocus.requestFocus());
    }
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
    final c = context.nd;
    final t = context.ndText;
    final p = _parsed;
    final errorText = _docsInvite
        ? tr(docsExampleServerKey)
        : (_error == null ? null : onboardingErrorText(_error!, _errorServer));
    final column = Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      mainAxisSize: MainAxisSize.min,
      children: [
        Text(tr('nd-first-start-title'), style: t.display),
        const SizedBox(height: 12),
        ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 400),
            child: Text(tr('nd-first-start-lead'), style: t.lead)),
        const SizedBox(height: 32),
        NdField(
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
              setState(() {});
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
        if (_insecureHost != null) ...[
          const SizedBox(height: 20),
          NdNotice(
            tone: NdTone.warning,
            text: tr('nd-invite-insecure', [_insecureHost]),
          ),
          const SizedBox(height: 16),
          Row(children: [
            NdButton(
                label: tr('nd-continue-anyway'),
                size: NdButtonSize.lg,
                onPressed: () => _submit(insecureOk: _insecureHost)),
            const SizedBox(width: 8),
            NdButton(
                label: translate('Cancel'),
                size: NdButtonSize.lg,
                kind: NdButtonKind.ghost,
                onPressed: () => setState(() => _insecureHost = null)),
          ]),
        ] else ...[
          const SizedBox(height: 20),
          NdButton.primary(
            label: translate('Continue'),
            size: NdButtonSize.lg,
            onPressed: _canContinue ? () => _submit() : null,
          ),
        ],
      ],
    );

    final bottom = Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      mainAxisSize: MainAxisSize.min,
      children: [
        NdButton.link(
            label: tr('nd-set-up-by-hand'), onPressed: widget.onSetUpByHand),
        const SizedBox(height: 6),
        Text(tr('nd-set-up-by-hand-hint'), style: t.small),
      ],
    );

    return LayoutBuilder(builder: (context, box) {
      // The mark's shapes at 350 px a square, running off the end (right,
      // or left in a right-to-left language) and bottom edges. Below 1100
      // wide they keep their place and get cut.
      const unit = 350 / 32;
      const size = 44 * unit;
      final left = (box.maxWidth - 431).clamp(669.0, double.infinity);
      return Stack(
        clipBehavior: Clip.hardEdge,
        children: [
          PositionedDirectional(
            start: left,
            top: box.maxHeight - 474,
            width: size,
            height: size,
            child: IgnorePointer(
              child: CustomPaint(
                painter: NdMarkPainter(
                    c.logoSquare, c.logoCircle, c.logoOverlap,
                    unit: unit),
              ),
            ),
          ),
          Positioned.fill(
            child: SingleChildScrollView(
              child: ConstrainedBox(
                constraints: BoxConstraints(minHeight: box.maxHeight),
                child: IntrinsicHeight(
                  child: Padding(
                    padding: const EdgeInsetsDirectional.only(start: 72, end: 32),
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        const Spacer(flex: 6),
                        const SizedBox(height: 50),
                        SizedBox(width: 452, child: column),
                        const SizedBox(height: 32),
                        const Spacer(flex: 5),
                        SizedBox(width: 452, child: bottom),
                        const SizedBox(height: 36),
                      ],
                    ),
                  ),
                ),
              ),
            ),
          ),
        ],
      );
    });
  }
}
