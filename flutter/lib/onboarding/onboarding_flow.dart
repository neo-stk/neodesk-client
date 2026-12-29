import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/common/widgets/nd/nd_dialog_host.dart';
import 'package:flutter_hbb/common/widgets/branding_logo.dart';
import 'package:flutter_hbb/companion/companion_links.dart'
    show ndCompanionMode;
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/desktop_setting_page.dart';
import 'package:flutter_hbb/desktop/pages/settings/settings_widgets.dart'
    show ServerSummary;
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:get/get.dart';
import 'package:window_manager/window_manager.dart';

import 'docs_server.dart';
import 'first_start_view.dart';
import 'joining_view.dart';
import 'onboarding_service.dart';
import 'setup_by_hand.dart';

/// Whether the main window shows the onboarding pages instead of Home.
bool onboardingShowsInPlaceOfHome(OnboardingState s, bool joinFlowOpen) {
  switch (s.phase) {
    case OnboardingPhase.notSetUp:
    case OnboardingPhase.joining:
    case OnboardingPhase.joinFailed:
      return true;
    case OnboardingPhase.joined:
      return joinFlowOpen;
    default:
      return false;
  }
}

/// First start and joining in the main window: follows the service and
/// opens the hand setup.
class OnboardingFlow extends StatefulWidget {
  const OnboardingFlow({
    super.key,
    required this.service,
    required this.onFinished,
    this.onSetUpByHand = openServerSetup,
    this.guardJoin = guardServerChange,
  });

  final OnboardingService service;

  /// Done on the joined screen, and when the hand setup takes over.
  final VoidCallback onFinished;

  /// Where Set up by hand leads: the Server settings.
  final VoidCallback onSetUpByHand;

  /// What a join from Try another code goes through first.
  final JoinGuard guardJoin;

  @override
  State<OnboardingFlow> createState() => _OnboardingFlowState();
}

class _OnboardingFlowState extends State<OnboardingFlow> {
  StreamSubscription<OnboardingState>? _sub;
  late OnboardingState _state = widget.service.current;
  bool _retry = false;

  @override
  void initState() {
    super.initState();
    _sub = widget.service.states.listen((s) {
      if (!mounted) return;
      setState(() {
        _state = s;
        // A join from the setup screen of Try another code shows its own
        // progress and result.
        if (s.phase == OnboardingPhase.joining ||
            s.phase == OnboardingPhase.joinFailed) {
          _retry = false;
        }
        if (s.accentHex != null && s.accentHex!.isNotEmpty) {
          BrandingModel.current.accentColor.value = s.accentHex!;
        }
      });
    });
  }

  @override
  void dispose() {
    _sub?.cancel();
    super.dispose();
  }

  /// Leaves a failed join behind, so that Back from the settings shows
  /// Home once a server is set, and the first start otherwise.
  void _setUpByHand() {
    widget.service.dismissFailedJoin();
    widget.onFinished();
    widget.onSetUpByHand();
  }

  Widget? _logo() => brandingSquareMark(BrandingModel.current,
      cacheKeyPrefix: 'branding-join', size: 34);

  @override
  Widget build(BuildContext context) {
    final s = _state;
    if (_retry ||
        s.phase == OnboardingPhase.notSetUp ||
        !onboardingShowsInPlaceOfHome(s, true)) {
      // Try another code keeps what was typed: the code to change and the
      // server it went to.
      final retry = _retry ? retryFieldsFor(s.link) : null;
      return FirstStartView(
        service: widget.service,
        onSetUpByHand: _setUpByHand,
        initialText: retry?.code,
        initialServer: retry?.server,
        guardJoin: _retry ? widget.guardJoin : null,
      );
    }
    return Obx(() {
      BrandingModel.current.logoEpoch.value;
      return JoiningView(
        state: s,
        logo: _logo(),
        // Only the joined screen shows the ID.
        deviceId: s.phase == OnboardingPhase.joined
            ? gFFI.serverModel.serverId.text
            : null,
        onDone: () {
          widget.service.dismissJoined();
          widget.onFinished();
        },
        onTryAnother: () => setState(() => _retry = true),
        onSetUpByHand: _setUpByHand,
        onTryAgain: (s.link ?? '').isEmpty
            ? null
            : () => widget.service.redeemJoin(s.link!),
      );
    });
  }
}

/// Counts the servers saved by hand or by a join from Settings, so pages
/// that show the server read it again.
final serverSettingsSaved = 0.obs;

/// Set up by hand from the first start: Settings opens at Server in place of
/// Home, with the hand setup over it. Back leads to Home once a server is
/// set. Without the Server settings only the hand setup opens. On an
/// installed computer that has a server (Set up by hand after a failed
/// join) the Server page opens without it: it changes the server only after
/// Unlock.
void openServerSetup(
    {Future<JoinLinkFacts> Function() facts = JoinLinkFacts.read}) async {
  if (!DesktopSettingPage.tabKeys.contains(SettingsTabKey.network)) {
    showSetupByHand();
    return;
  }
  final locked = (await facts()).serverLocked;
  DesktopSettingPage.switch2page(SettingsTabKey.network);
  if (locked) return;
  WidgetsBinding.instance.addPostFrameCallback((_) => showSetupByHand());
}

/// The hand setup dialog with today's server settings, saved through
/// setServerConfig (the same checks as the old ID/Relay Server dialog).
Future<void> showSetupByHand() async {
  final options = jsonDecodeOptions(await bind.mainGetOptions());
  final current = ServerConfig.fromOptions(options);
  final locked = isOptionFixed('custom-rendezvous-server') ||
      bind.mainGetBuildinOption(key: kOptionHideServerSetting) == 'Y';
  await showNdDialog<void>((close, setState) => SetupByHandDialog(
        initial: HandSetup(
          idServer: current.idServer,
          key: current.key,
          relayServer: current.relayServer,
          apiServer: current.apiServer,
        ),
        locked: locked,
        onCancel: close,
        onSave: (h) async {
          final errs = [RxString(''), RxString(''), RxString(''), RxString('')];
          final ok = await setServerConfig(
            null,
            errs,
            ServerConfig(
              idServer: h.idServer,
              relayServer: h.relayServer,
              apiServer: h.apiServer,
              key: h.key,
            ),
          );
          if (ok) {
            serverSettingsSaved.value++;
            close();
            return const HandSetupErrors();
          }
          return handSetupErrorsFrom([for (final r in errs) r.value]);
        },
      ));
}

/// Join a server from Settings: the first-start fields in a dialog, the
/// server address once the text is a bare code (filled with the console of
/// an earlier join, [knownConsole]). When the computer already has a
/// server, it first asks to leave it, and says that the device password that
/// server's console set ([consolePassword]) ends with it. The dialog stays
/// until the join ends: it closes once the computer joined and shows why when
/// the join failed.
Future<void> showJoinServerDialog(OnboardingService service,
    {required String currentServer,
    String knownConsole = '',
    bool consolePassword = false}) async {
  await showNdDialog<void>((close, _) => _JoinServerDialog(
        service: service,
        currentServer: currentServer,
        knownConsole: knownConsole,
        consolePassword: consolePassword,
        close: close,
      ));
}

/// The end of the join [service] just started: its state once it is no
/// longer joining.
Future<OnboardingState> joinOutcome(OnboardingService service) {
  final now = service.current;
  if (now.phase != OnboardingPhase.joining) return Future.value(now);
  return service.states.firstWhere((s) => s.phase != OnboardingPhase.joining);
}

class _JoinServerDialog extends StatefulWidget {
  const _JoinServerDialog({
    required this.service,
    required this.currentServer,
    required this.knownConsole,
    required this.consolePassword,
    required this.close,
  });

  final OnboardingService service;
  final String currentServer;
  final String knownConsole;
  final bool consolePassword;
  final VoidCallback close;

  @override
  State<_JoinServerDialog> createState() => _JoinServerDialogState();
}

class _JoinServerDialogState extends State<_JoinServerDialog> {
  final _invite = TextEditingController();
  late final _server = TextEditingController(text: widget.knownConsole);
  String? _error;
  String? _serverError;

  /// The console of a plain HTTP join the person was warned about; the
  /// next Continue joins it (L468).
  String? _insecureHost;

  /// The server of the join that runs, null while none runs.
  String? _joining;
  OnboardingState? _failed;

  @override
  void dispose() {
    _invite.dispose();
    _server.dispose();
    super.dispose();
  }

  Future<void> _submit() async {
    if (_joining != null) return;
    final input = InviteInput.parse(_invite.text);
    if (input.kind == InviteKind.invalid || input.kind == InviteKind.empty) {
      setState(() => _error = tr('nd-invite-error-not-invite'));
      return;
    }
    if (!input.needsServer && isDocsExampleServer(_invite.text)) {
      setState(() => _error = tr(docsExampleServerKey));
      return;
    }
    final text = joinTextFor(_invite.text, _server.text);
    if (text == null) {
      setState(() => _serverError = tr('nd-invite-server-missing'));
      return;
    }
    if (input.needsServer && isDocsExampleServer(_server.text)) {
      setState(() => _serverError = tr(docsExampleServerKey));
      return;
    }
    final joined = InviteInput.parse(text);
    if (input.needsServer && joined.kind != InviteKind.joinLink) {
      setState(() => _serverError = tr(notAServerKey));
      return;
    }
    final newHost = joined.host ?? '';
    // As the invite installer: a console on plain HTTP is named and joined
    // only after Continue anyway.
    if (joined.isPlainHttp && _insecureHost != newHost) {
      setState(() => _insecureHost = newHost);
      return;
    }
    final currentServer = widget.currentServer;
    if (currentServer.isNotEmpty &&
        newHost.isNotEmpty &&
        !isSameServer(currentServer, newHost)) {
      final go = await showNdDialog<bool>((c2, _) => NdDialog(
            title: tr('nd-join-leave-title'),
            width: 480,
            onClose: () => c2(false),
            closeTooltip: translate('Close'),
            children: [
              Text(tr('nd-join-leave', [currentServer, newHost]),
                  style: Get.context!.ndText.body),
              if (widget.consolePassword)
                Text(tr('nd-join-leave-password'),
                        style: Get.context!.ndText.body)
                    .marginOnly(top: 12),
            ],
            actions: [
              NdButton(label: translate('Cancel'), onPressed: () => c2(false)),
              NdButton.primary(label: tr('nd-join'), onPressed: () => c2(true)),
            ],
          ));
      if (go != true || !mounted) return;
    }
    setState(() {
      _joining = newHost;
      _failed = null;
    });
    await widget.service.redeemJoin(
        joinRequestFor(_invite.text, _server.text, widget.knownConsole) ??
            text);
    final outcome = await joinOutcome(widget.service);
    if (!mounted) return;
    if (outcome.phase == OnboardingPhase.joined) {
      serverSettingsSaved.value++;
      widget.close();
      return;
    }
    setState(() {
      _joining = null;
      _failed = outcome;
    });
  }

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    final joining = _joining;
    final failed = _failed;
    return NdDialog(
      title: tr('nd-join-a-server'),
      width: 520,
      onClose: widget.close,
      closeTooltip: translate('Close'),
      children: [
        NdField(
          label: tr('nd-invite-field'),
          hint: tr('nd-invite-hint'),
          error: _error,
          controller: _invite,
          large: true,
          mono: true,
          autofocus: true,
          enabled: joining == null,
          onChanged: (_) => setState(() {
            _error = null;
            _insecureHost = null;
          }),
          onSubmitted: (_) => _submit(),
        ),
        if (InviteInput.parse(_invite.text).needsServer)
          NdField(
            label: tr('nd-invite-server-field'),
            hint: tr('nd-invite-server-hint'),
            error: _serverError,
            controller: _server,
            large: true,
            enabled: joining == null,
            onChanged: (_) => setState(() {
              _serverError = null;
              _insecureHost = null;
            }),
            onSubmitted: (_) => _submit(),
          ),
        if (_insecureHost != null && joining == null)
          NdNotice(
              tone: NdTone.warning,
              text: tr('nd-invite-insecure', [_insecureHost])),
        if (joining != null)
          Row(children: [
            const NdSpinner(),
            const SizedBox(width: 10),
            Expanded(
                child: Text(tr('nd-join-progress-title', [joining]),
                    style: t.body)),
          ]),
        if (failed != null) ...[
          NdNotice(tone: NdTone.danger, text: joinFailedNotice(failed)),
          if (joinFailedNext(failed) case final next?)
            Text(next, style: t.body),
        ],
      ],
      actions: [
        NdButton(label: translate('Cancel'), onPressed: widget.close),
        NdButton.primary(
            label: _insecureHost != null
                ? tr('nd-continue-anyway')
                : translate('Continue'),
            onPressed: joining == null ? _submit : null),
      ],
    );
  }
}

Map<String, dynamic> jsonDecodeOptions(String raw) {
  try {
    final v = jsonDecode(raw);
    if (v is Map<String, dynamic>) return v;
  } catch (_) {}
  return {};
}

/// Join links whose question is open. A link that starts the app arrives
/// twice, from uni_links and from the start arguments, and is asked once.
final Set<String> _joinLinksAsked = {};

/// What a join link checks before its question: whether this computer is
/// installed, and the server it is on, as the Server page shows it.
class JoinLinkFacts {
  const JoinLinkFacts(
      {required this.installed,
      required this.currentServer,
      this.byAdministrator = false});

  final bool installed;

  /// The ID server; empty without a server.
  final String currentServer;

  /// Only an administrator moves this computer to another server, as the
  /// installed Companion on Windows. The unlock PIN doesn't count there, and
  /// the core asks for the rights and the administrator for their yes when it
  /// joins (src/onboard/companion_move.rs).
  final bool byAdministrator;

  static Future<JoinLinkFacts> read() async => JoinLinkFacts(
        installed: !isWeb && bind.mainIsInstalled(),
        currentServer: ServerConfig.fromOptions(
                jsonDecodeOptions(await bind.mainGetOptions()))
            .idServer,
        byAdministrator: isWindows && ndCompanionMode,
      );

  /// Whether the Server page keeps the server locked until Unlock: an
  /// installed computer that has a server.
  bool get serverLocked => installed && ServerSummary.isSet(currentServer);

  /// Whether a join link to [linkHost] needs Unlock first: on an installed
  /// computer that has a server, joining another one changes the server,
  /// which the Server page keeps locked until Unlock. The first setup, a
  /// link to the server the computer is on and a computer that runs without
  /// installing ask nothing more.
  bool needsUnlock(String linkHost) => !byAdministrator && isMove(linkHost);

  /// Whether joining [linkHost] takes an installed computer off its server.
  bool isMove(String linkHost) =>
      serverLocked && !isSameServer(currentServer, linkHost);
}

/// A neodesk://join link opens a question naming the server before the
/// computer joins it (plain HTTP links also carry the warning). On an
/// installed computer that has another server the question asks for Unlock
/// ([JoinLinkFacts.needsUnlock], [unlock]), and the join starts once it
/// worked; [onNo] runs when the person says no. Support links and anything
/// else go straight to [handle].
Future<void> confirmOnboardingLink(
    String link, void Function(String link) handle,
    {Future<JoinLinkFacts> Function() facts = JoinLinkFacts.read,
    Future<void> Function(void Function() onUnlock) unlock = unlockSettings,
    void Function()? onNo}) async {
  final input = InviteInput.parse(link);
  if ((input.kind == InviteKind.joinLink ||
          input.kind == InviteKind.supportLink) &&
      isDocsExampleServer(link)) {
    await _sayDocsExample();
    return;
  }
  if (input.kind != InviteKind.joinLink) {
    handle(link);
    return;
  }
  if (!_joinLinksAsked.add(link)) return;
  try {
    await _askBeforeJoining(input, link, handle, await facts(), unlock, onNo);
  } finally {
    _joinLinksAsked.remove(link);
  }
}

/// Started by a link: waits until the window has its first frame and brings
/// it to the front.
Future<void> _showWindowForLink() async {
  for (var i = 0; i < 50 && globalKey.currentContext == null; i++) {
    await Future<void>.delayed(const Duration(milliseconds: 100));
  }
  if (isDesktop) {
    try {
      await windowManager.show();
      await windowManager.focus();
    } catch (_) {}
  }
}

/// A link to the docs' example server: says so instead of joining.
Future<void> _sayDocsExample() async {
  await _showWindowForLink();
  await showNdDialog<void>((close, _) => NdDialog(
        title: tr('nd-join-a-server'),
        width: 480,
        onClose: close,
        closeTooltip: translate('Close'),
        children: [
          Text(tr(docsExampleServerKey),
              style: globalKey.currentContext!.ndText.body),
        ],
        actions: [
          NdButton.primary(label: translate('OK'), onPressed: close),
        ],
      ));
}

Future<void> _askBeforeJoining(
    InviteInput input,
    String link,
    void Function(String link) handle,
    JoinLinkFacts facts,
    Future<void> Function(void Function() onUnlock) unlock,
    void Function()? onNo) async {
  await _showWindowForLink();
  final host = input.host ?? '';
  if (!await _joinQuestion(host, facts, plainHttp: input.isPlainHttp)) {
    onNo?.call();
    return;
  }
  if (facts.needsUnlock(host)) {
    await unlock(() => handle(link));
  } else {
    handle(link);
  }
}

/// The question before a join to [host]: what joining means, or, on an
/// installed computer that has another server, which one that is and that it
/// needs Unlock. True for Join (Unlock).
Future<bool> _joinQuestion(String host, JoinLinkFacts facts,
    {bool plainHttp = false}) async {
  final locked = facts.needsUnlock(host);
  final ok = await showNdDialog<bool>((close, _) {
    final t = globalKey.currentContext!.ndText;
    return NdDialog(
      title: tr('nd-join-link-title', [host]),
      width: 480,
      onClose: () => close(false),
      closeTooltip: translate('Close'),
      children: [
        Text(
            locked
                ? tr('nd-join-link-unlock', [facts.currentServer, host])
                : facts.isMove(host)
                    // The administrator reads the rest in their own question
                    ? tr('nd-join-link-now', [facts.currentServer])
                    : tr('nd-join-link-text', [host]),
            style: t.body),
        if (plainHttp)
          NdNotice(
              tone: NdTone.warning, text: tr('nd-invite-insecure', [host])),
      ],
      actions: [
        NdButton(label: translate('Cancel'), onPressed: () => close(false)),
        NdButton.primary(
            label: locked
                ? tr('nd-set-unlock')
                : (plainHttp ? tr('nd-continue-anyway') : tr('nd-join')),
            onPressed: () => close(true)),
      ],
    );
  });
  return ok == true;
}

/// Runs [join] to [host] from Try another code after a failed join: at
/// once, or, on an installed computer that has another server, after the
/// question and the Unlock a join link asks for.
Future<void> guardServerChange(String host, Future<void> Function() join,
    {Future<JoinLinkFacts> Function() facts = JoinLinkFacts.read,
    Future<void> Function(void Function() onUnlock) unlock =
        unlockSettings}) async {
  final f = await facts();
  if (!f.isMove(host)) return join();
  if (!await _joinQuestion(host, f)) return;
  if (!f.needsUnlock(host)) return join();
  await unlock(() => join());
}
