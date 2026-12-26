import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:math';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/common/widgets/nd/isolation_notice.dart';
import 'package:flutter_hbb/common/widgets/custom_password.dart';
import 'package:flutter_hbb/common/widgets/login.dart' show loginDialog;
import 'package:flutter_hbb/common/widgets/scam_warning.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/connection_page.dart';
import 'package:flutter_hbb/desktop/pages/desktop_setting_page.dart'
    show
        consolePasswordEndedLine,
        kOptionNdConsolePassword,
        kOptionNdPasswordNotice,
        kOptionNdUnattendedAccess,
        kOptionNdWazuhNotice,
        passwordAgainLine,
        unattendedOffLine,
        wazuhNoticeLine;
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart';
import 'package:flutter_hbb/desktop/pages/nd_chat_page.dart';
import 'package:flutter_hbb/desktop/widgets/update_check.dart';
import 'package:flutter_hbb/desktop/widgets/update_progress.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/common/widgets/powered_by_badge.dart';
import 'package:flutter_hbb/models/nd_chat_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/server_model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:flutter_hbb/onboarding/onboarding_flow.dart';
import 'package:flutter_hbb/onboarding/docs_server.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_hbb/utils/multi_window_manager.dart';
import 'package:flutter_hbb/utils/platform_channel.dart';
import 'package:get/get.dart';
import 'package:http/http.dart' as http;
import 'package:provider/provider.dart';
import 'package:qr_flutter/qr_flutter.dart';
import 'package:url_launcher/url_launcher.dart';
import 'package:window_manager/window_manager.dart';
import 'package:window_size/window_size.dart' as window_size;

/// The version whose update notice was closed on the home screen.
const _kUpdateNoticeClosed = 'nd-update-notice-closed';

/// Home: this computer on the left, connect to another computer on the
/// right (DESIGN.md, Home). Without a server, first start and joining take
/// its place.
class DesktopHomePage extends StatefulWidget {
  const DesktopHomePage({Key? key}) : super(key: key);

  @override
  State<DesktopHomePage> createState() => _DesktopHomePageState();
}

class _DesktopHomePageState extends State<DesktopHomePage>
    with AutomaticKeepAliveClientMixin, WidgetsBindingObserver {
  @override
  bool get wantKeepAlive => true;

  var systemError = '';
  StreamSubscription? _uniLinksSubscription;
  StreamSubscription<OnboardingState>? _onboardingSub;
  var svcStopped = false.obs;

  /// The service isn't running (its pipe doesn't answer): the ID and
  /// password are greyed.
  final _serviceDown = false.obs;
  var watchIsCanScreenRecording = false;
  var watchIsProcessTrust = false;
  var watchIsInputMonitoring = false;
  var watchIsCanRecordAudio = false;
  Timer? _updateTimer;
  bool isCardClosed = false;
  final _genericServerController = TextEditingController();
  var _genericSetupBusy = false;
  var _genericSetupMessage = '';
  bool _joinFlowOpen = false;

  /// The option neodesk-device-standing, which says whether the server has
  /// this computer as an added device (serverHasComputer).
  final _standing = ''.obs;

  /// The local option [kOptionNdPasswordNotice]. The person's server process
  /// writes it, so it is read from the file, at the start and whenever the
  /// window comes to the front.
  final _passwordNotice = ''.obs;

  /// The code to add this computer shows on purpose although the server has
  /// the computer already.
  final _pairingShown = false.obs;

  final RxBool _block = false.obs;

  final GlobalKey _childKey = GlobalKey();

  OnboardingService get _onboarding => OnboardingService.instance;

  @override
  Widget build(BuildContext context) {
    super.build(context);
    final state = _onboarding.current;
    if (!bind.isIncomingOnly() &&
        !bind.isOutgoingOnly() &&
        onboardingShowsInPlaceOfHome(state, _joinFlowOpen)) {
      return OnboardingFlow(
        service: _onboarding,
        onFinished: () => setState(() => _joinFlowOpen = false),
      );
    }
    final isIncomingOnly = bind.isIncomingOnly();
    final isOutgoingOnly = bind.isOutgoingOnly();
    return NdChatHome(
      home: _buildBlock(
        child: ChangeNotifierProvider.value(
          value: gFFI.serverModel,
          child: HomeLayout(
            left: isOutgoingOnly ? null : buildLeftPane(context),
            right: isIncomingOnly ? null : const ConnectionPage(),
          ),
        ),
      ),
    );
  }

  Widget _buildBlock({required Widget child}) {
    return buildRemoteBlock(
        block: _block, mask: true, use: canBeBlocked, child: child);
  }

  Widget buildLeftPane(BuildContext context) {
    final isIncomingOnly = bind.isIncomingOnly();
    final isGenericSupport = isIncomingOnly &&
        bind.mainGetOptionSync(key: 'api-server').trim().isEmpty;
    return Consumer<ServerModel>(builder: (context, model, _) {
      return Obx(() {
        // Rebuild when help cards change (update url, branding).
        final updateUrl = stateGlobal.updateUrl.value;
        final branding = BrandingModel.current;
        final company = branding.companyName.value.trim();
        final signOut = gFFI.userModel.serverSignOut;
        // The server switched unattended access off: why the permanent
        // password lets nobody in
        final unattendedLine = unattendedOffLine(
            bind.mainGetOptionSync(key: kOptionNdUnattendedAccess));
        final endedPasswordLine = consolePasswordEndedLine(
            bind.mainGetOptionSync(key: kOptionNdConsolePassword),
            permanentSet: _permanentPasswordSet());
        final passwordLine = _passwordLine();
        final wazuhLine =
            wazuhNoticeLine(bind.mainGetOptionSync(key: kOptionNdWazuhNotice));
        final notices = <Widget>[
          if (unattendedLine != null)
            Text(unattendedLine,
                key: const ValueKey('nd-home-unattended-off'),
                style: context.ndText.body
                    .copyWith(color: context.nd.textMuted)),
          if (endedPasswordLine != null)
            NdNotice(
              key: const ValueKey('nd-home-console-password-ended'),
              tone: NdTone.warning,
              text: endedPasswordLine,
              action: NdIconButton(
                  icon: NdIcons.close,
                  tooltip: translate('Close'),
                  onPressed: () async {
                    await bind.mainSetOption(
                        key: kOptionNdConsolePassword, value: '');
                    setState(() {});
                  }),
            ),
          if (passwordLine != null)
            NdNotice(
              key: const ValueKey('nd-home-password-again'),
              tone: NdTone.warning,
              text: passwordLine,
              action: NdIconButton(
                  icon: NdIcons.close,
                  tooltip: translate('Close'),
                  onPressed: _closePasswordNotice),
            ),
          if (wazuhLine != null)
            NdNotice(
              key: const ValueKey('nd-home-wazuh-notice'),
              text: wazuhLine,
              action: NdIconButton(
                  icon: NdIcons.close,
                  tooltip: translate('Close'),
                  onPressed: () async {
                    await bind.mainSetOption(
                        key: kOptionNdWazuhNotice, value: '');
                    setState(() {});
                  }),
            ),
          if (signOut.ended.value)
            SignedOutNotice(onSignIn: loginDialog, onClose: signOut.clear),
          // While the device's IT isolates this computer
          IsolationNotice(
            read: () => bind.mainGetOptionSync(key: kOptionNdIsolationNote),
            translate: translate,
            padding: EdgeInsets.zero,
          ),
          buildUpdateNotice(updateUrl),
          buildPresetPasswordWarning(),
          ...buildHelpNotices(),
          if (isGenericSupport) buildGenericSupportSetup(context),
          if (isIncomingOnly && !isGenericSupport) buildPairing(context),
        ];
        final onlyClick = model.approveMode == 'click';
        final permanentOnly =
            !onlyClick && model.verificationMethod == kUsePermanentPassword;
        final phone = branding.phone.value.trim();
        final email = branding.email.value.trim();
        final website = branding.website.value.trim();
        Widget column = ThisComputerColumn(
          key: _childKey,
          id: model.serverId.text,
          password: onlyClick ? null : model.serverPasswd.text,
          permanentOnly: permanentOnly,
          onlyClick: onlyClick,
          status: const HomeStatus(NdStatusKind.wait, ''),
          statusWidget: OnlineStatusWidget(
            onSvcStatusChanged: () {
              if (isIncomingOnly && isInHomePage()) {
                Future.delayed(const Duration(milliseconds: 300), () {
                  _updateWindowSize();
                });
              }
            },
          ),
          notices: notices,
          chat: NdChatEntry(
              model: NdChatService.instance.model,
              onOpen: NdChatService.instance.show),
          unavailable: _serviceDown.value,
          onNewPassword: permanentOnly
              ? null
              : () async => bind.mainUpdateTemporaryPassword(),
          support: branding.hasContactOrLogo || company.isNotEmpty
              ? HomeSupportContact(
                  company: company.isNotEmpty ? company : translate('Support'),
                  phone: phone,
                  email: email,
                  website: website,
                  onPhone: phone.isEmpty
                      ? null
                      : () => launchUrl(Uri(scheme: 'tel', path: phone)),
                  onEmail: email.isEmpty
                      ? null
                      : () => launchUrl(Uri(scheme: 'mailto', path: email)),
                  onWebsite: website.isEmpty
                      ? null
                      : () => launchUrl(Uri.parse(
                          BrandingModel.normalizeWebsiteUrl(website))),
                )
              : null,
          poweredBy: poweredByBadge(),
          footer: isIncomingOnly
              ? Align(
                  alignment: Alignment.centerRight,
                  child: NdButton(
                    label: translate('Quit'),
                    onPressed: () {
                      SystemNavigator.pop(); // Close the application
                      // https://github.com/flutter/flutter/issues/66631
                      if (isWindows) {
                        exit(0);
                      }
                    },
                  ),
                )
              : null,
        );
        if (!isIncomingOnly) return column;
        // Notices, the pairing QR code and the chat come and go after the
        // first frame: the window follows the column's height.
        return NotificationListener<SizeChangedLayoutNotification>(
          onNotification: (_) {
            WidgetsBinding.instance
                .addPostFrameCallback((_) => _updateWindowSize());
            return true;
          },
          child: SizeChangedLayoutNotifier(child: column),
        );
      });
    });
  }

  bool _permanentPasswordSet() =>
      bind.mainGetCommonSync(key: 'permanent-password-set') == 'true';

  /// Asks the service only while there may be something to say.
  String? _passwordLine() {
    final notice = _passwordNotice.value;
    return notice.startsWith('show')
        ? passwordAgainLine(notice,
            permanentSet: _permanentPasswordSet(),
            twoFactorSet: bind.mainHasValid2FaSync())
        : null;
  }

  void _readPasswordNotice() => _passwordNotice.value =
      bind.mainGetLocalOptionFromFile(key: kOptionNdPasswordNotice);

  Future<void> _closePasswordNotice() async {
    _passwordNotice.value = 'closed';
    await bind.mainSetLocalOption(
        key: kOptionNdPasswordNotice, value: 'closed');
  }

  /// The notice that a newer release is out, until it is closed for that
  /// version.
  Widget buildUpdateNotice(String updateUrl) {
    if (updateUrl.isEmpty) return const SizedBox.shrink();
    final version = versionOfReleaseUrl(updateUrl);
    if (bind.mainGetLocalOption(key: _kUpdateNoticeClosed) == version) {
      return const SizedBox.shrink();
    }
    final canInstall = canInstallUpdates();
    return UpdateNotice(
      version: version,
      canInstall: canInstall,
      onWhatsNew: () => launchUrl(Uri.parse(updateUrl)),
      onAction: () => canInstall
          ? handleUpdate(updateUrl)
          : launchUrl(Uri.parse(updateUrl)),
      onClose: () async {
        await bind.mainSetLocalOption(key: _kUpdateNoticeClosed, value: version);
        if (mounted) setState(() {});
      },
    );
  }

  /// The old help cards as notices above the ID panel: not installed,
  /// macOS permissions, the background service, SELinux and Wayland.
  List<Widget> buildHelpNotices() {
    final hideCards =
        bind.mainGetBuildinOption(key: kOptionHideHelpCards) == 'Y';
    Widget notice(String text,
        {NdTone tone = NdTone.warning,
        String? action,
        VoidCallback? onAction,
        String? help,
        String? link,
        String? closeOption,
        bool always = false}) {
      if (hideCards && !always) return const SizedBox.shrink();
      return NdNotice(
        tone: tone,
        text: text,
        action: Row(mainAxisSize: MainAxisSize.min, children: [
          if (help != null && link != null)
            NdButton.link(
                label: help, onPressed: () => launchUrl(Uri.parse(link))),
          if (action != null) ...[
            const SizedBox(width: 12),
            NdButton(
                label: action, size: NdButtonSize.sm, onPressed: onAction),
          ],
          if (closeOption != null) ...[
            const SizedBox(width: 4),
            NdIconButton(
              icon: NdIcons.close,
              tooltip: translate('Close'),
              onPressed: () async {
                await bind.mainSetLocalOption(key: closeOption, value: 'N');
                if (mounted) setState(() => isCardClosed = true);
              },
            ),
          ],
        ]),
      );
    }

    if (systemError.isNotEmpty) {
      return [notice(translate(systemError), tone: NdTone.danger, always: true)];
    }
    if (isWindows && !bind.isDisableInstallation()) {
      if (!bind.mainIsInstalled()) {
        return [
          notice(tr('nd-home-not-installed'),
              action: translate('Install'), onAction: () async {
            await rustDeskWinManager.closeAllSubWindows();
            bind.mainGotoInstall();
          })
        ];
      }
      if (!bind.isOutgoingOnly() &&
          !svcStopped.value &&
          !bind.mainIsInstalledDaemon(prompt: false)) {
        return [
          notice(tr('nd-home-daemon'),
              action: translate('Install'), always: true, onAction: () async {
            await rustDeskWinManager.closeAllSubWindows();
            await start_service(true);
          })
        ];
      }
    } else if (isMacOS) {
      final isOutgoingOnly = bind.isOutgoingOnly();
      final help = tr('nd-help');
      final link = ndDocsUrl(kNdMacPermissionsDocs);
      final missing = macPermissionToAsk(
        outgoingOnly: isOutgoingOnly,
        incomingOnly: bind.isIncomingOnly(),
        screenRecording: () => bind.mainIsCanScreenRecording(prompt: false),
        accessibility: () => bind.mainIsProcessTrusted(prompt: false),
        inputMonitoring: () => bind.mainIsCanInputMonitoring(prompt: false),
      );
      if (missing == MacPermission.screenRecording) {
        return [
          notice(tr('nd-home-perm-screen'),
              action: tr('nd-home-open-system-settings'),
              help: help,
              link: link, onAction: () {
            bind.mainIsCanScreenRecording(prompt: true);
            watchIsCanScreenRecording = true;
          })
        ];
      } else if (missing == MacPermission.accessibility) {
        return [
          notice(tr('nd-home-perm-accessibility'),
              action: tr('nd-home-open-system-settings'),
              help: help,
              link: link, onAction: () {
            bind.mainIsProcessTrusted(prompt: true);
            watchIsProcessTrust = true;
          })
        ];
      } else if (missing == MacPermission.inputMonitoring) {
        // Your own keyboard in sessions to other computers
        return [
          notice(translate('config_input'),
              action: tr('nd-home-open-system-settings'),
              help: help,
              link: link, onAction: () {
            bind.mainIsCanInputMonitoring(prompt: true);
            watchIsInputMonitoring = true;
          })
        ];
      } else if (!isOutgoingOnly &&
          !svcStopped.value &&
          bind.mainIsInstalled() &&
          !bind.mainIsInstalledDaemon(prompt: false)) {
        return [
          notice(tr('nd-home-daemon'),
              action: translate('Install'),
              always: true,
              onAction: () => bind.mainIsInstalledDaemon(prompt: true))
        ];
      }
    } else if (isLinux) {
      if (bind.isOutgoingOnly()) return [];
      final cards = <Widget>[];
      if (bind.isSelinuxEnforcing()) {
        const keyShowSelinuxHelpTip = 'show-selinux-help-tip';
        if (bind.mainGetLocalOption(key: keyShowSelinuxHelpTip) != 'N') {
          cards.add(notice(translate('selinux_tip'),
              tone: NdTone.info,
              help: tr('nd-help'),
              link: ndDocsUrl(kNdSelinuxDocs),
              closeOption: keyShowSelinuxHelpTip));
        }
      }
      if (bind.mainCurrentIsWayland()) {
        cards.add(notice(translate('wayland_experiment_tip'),
            tone: NdTone.info,
            help: tr('nd-help'),
            link: ndDocsUrl(kNdLinuxLoginScreenDocs)));
      }
      // Empty where the login screen can be reached (an installed package with DRM capture, or
      // an X11 login screen); otherwise what to do about it. Also in a Wayland session, which
      // usually comes with a Wayland login screen.
      final loginNotice = bind.mainGetCommonSync(key: 'login-screen-notice');
      if (loginNotice.isNotEmpty) {
        cards.add(notice(tr(loginNotice),
            tone: NdTone.info,
            help: tr('nd-help'),
            link: ndDocsUrl(kNdLinuxLoginScreenDocs)));
      }
      // GNOME shows no tray icon without the AppIndicator extension, and
      // nothing else says the app has a tray menu (tray_model.rs).
      const keyShowTrayTip = 'show-tray-missing-tip';
      final trayNotice = bind.mainGetCommonSync(key: 'tray-notice');
      if (trayNotice.isNotEmpty &&
          bind.mainGetLocalOption(key: keyShowTrayTip) != 'N') {
        cards.add(notice(tr(trayNotice),
            tone: NdTone.info,
            help: tr('nd-help'),
            link: kGnomeAppIndicatorExtensionUrl,
            closeOption: keyShowTrayTip));
      }
      return cards;
    }
    return [];
  }

  Widget buildGenericSupportSetup(BuildContext context) {
    return SupportSetupCard(
      controller: _genericServerController,
      busy: _genericSetupBusy,
      message: _genericSetupMessage,
      onConnect: _configureGenericSupport,
    );
  }

  /// The code to add this computer while the server doesn't have it, else
  /// a link that shows it on purpose.
  Widget buildPairing(BuildContext context) {
    final server = bind.mainGetOptionSync(key: 'api-server').trim();
    final deviceId = pairingDeviceId(
        gFFI.serverModel.serverId.text, gFFI.serverModel.emptyIdShow);
    if (server.isEmpty || deviceId.isEmpty) return const SizedBox.shrink();
    final added =
        serverHasComputer(_standing.value, deviceId: deviceId, apiServer: server);
    final card = buildGenericPairingQr(context);
    return PairingSection(
      added: added,
      shown: _pairingShown.value,
      card: card,
      onShow: () => _pairingShown.value = true,
      onHide: () => _pairingShown.value = false,
    );
  }

  Widget buildGenericPairingQr(BuildContext context) {
    final server = bind.mainGetOptionSync(key: 'api-server').trim();
    final deviceId = pairingDeviceId(
        gFFI.serverModel.serverId.text, gFFI.serverModel.emptyIdShow);
    if (server.isEmpty || deviceId.isEmpty) {
      return const SizedBox.shrink();
    }
    final payload = jsonEncode({
      'type': 'neodesk-agent-pairing',
      'version': 1,
      'server': server,
      'device_id': deviceId,
    });
    return PairingQrCard(
      code: QrImageView(
          data: payload, size: 170, backgroundColor: context.nd.white),
      deviceId: deviceId,
    );
  }

  Future<void> _configureGenericSupport() async {
    final input = _genericServerController.text.trim();
    final origin = supportServerOrigin(input);
    if (origin == null) {
      setState(() =>
          _genericSetupMessage = tr('nd-home-support-setup-error-address'));
      return;
    }
    if (isDocsExampleServer(input)) {
      setState(() => _genericSetupMessage = translate(docsExampleServerKey));
      return;
    }
    setState(() {
      _genericSetupBusy = true;
      _genericSetupMessage = '';
    });
    void fail(String message) {
      if (mounted) setState(() => _genericSetupMessage = message);
    }

    try {
      final http.Response response;
      try {
        response = await http.get(Uri.parse('$origin/api/server-key'));
      } catch (error) {
        debugPrint('support setup: $origin unreachable: $error');
        fail(tr('nd-home-support-setup-error-unreachable'));
        return;
      }
      Object? serverKey;
      if (response.statusCode >= 200 && response.statusCode < 300) {
        try {
          final decoded = jsonDecode(response.body);
          serverKey = decoded is Map ? decoded['key'] : null;
        } catch (_) {}
      }
      if (serverKey is! String || serverKey.trim().isEmpty) {
        debugPrint('support setup: $origin answered ${response.statusCode} '
            'without a server key');
        fail(tr('nd-home-support-setup-error-not-neodesk'));
        return;
      }
      final authority = supportIdServer(origin);
      await bind.mainSetOption(key: 'custom-rendezvous-server', value: authority);
      await bind.mainSetOption(key: 'relay-server', value: authority);
      await bind.mainSetOption(key: 'api-server', value: origin);
      await bind.mainSetOption(key: 'key', value: serverKey.trim());
      if (mounted) setState(() => _genericSetupMessage = '');
    } finally {
      if (mounted) setState(() => _genericSetupBusy = false);
    }
  }

  @override
  void initState() {
    super.initState();
    _readPasswordNotice();
    _updateTimer = periodic_immediate(const Duration(seconds: 1), () async {
      await gFFI.serverModel.fetchID();
      final standing = bind.mainGetOptionSync(key: 'neodesk-device-standing');
      if (_standing.value != standing) _standing.value = standing;
      if (_passwordNotice.value.startsWith('show') && _passwordLine() == null) {
        await _closePasswordNotice();
      }
      final error = await bind.mainGetError();
      if (systemError != error) {
        systemError = error;
        setState(() {});
      }
      final v = await mainGetBoolOption(kOptionStopService);
      if (v != svcStopped.value) {
        svcStopped.value = v;
        setState(() {});
      }
      try {
        final status = jsonDecode(await bind.mainGetConnectStatus());
        _serviceDown.value = status['status_reason'] == 'ipc_disconnected';
      } catch (_) {}
      if (watchIsCanScreenRecording) {
        if (bind.mainIsCanScreenRecording(prompt: false)) {
          watchIsCanScreenRecording = false;
          setState(() {});
        }
      }
      if (watchIsProcessTrust) {
        if (bind.mainIsProcessTrusted(prompt: false)) {
          watchIsProcessTrust = false;
          setState(() {});
        }
      }
      if (watchIsInputMonitoring) {
        if (bind.mainIsCanInputMonitoring(prompt: false)) {
          watchIsInputMonitoring = false;
          // Do not notify for now.
          // Monitoring may not take effect until the process is restarted.
          // rustDeskWinManager.call(
          //     WindowType.RemoteDesktop, kWindowDisableGrabKeyboard, '');
          setState(() {});
        }
      }
      if (watchIsCanRecordAudio) {
        if (isMacOS) {
          Future.microtask(() async {
            if ((await osxCanRecordAudio() ==
                PermissionAuthorizeType.authorized)) {
              watchIsCanRecordAudio = false;
              setState(() {});
            }
          });
        } else {
          watchIsCanRecordAudio = false;
          setState(() {});
        }
      }
    });
    Get.put<RxBool>(svcStopped, tag: 'stop-service');
    rustDeskWinManager.registerActiveWindowListener(onActiveWindowChanged);

    screenToMap(window_size.Screen screen) => {
          'frame': {
            'l': screen.frame.left,
            't': screen.frame.top,
            'r': screen.frame.right,
            'b': screen.frame.bottom,
          },
          'visibleFrame': {
            'l': screen.visibleFrame.left,
            't': screen.visibleFrame.top,
            'r': screen.visibleFrame.right,
            'b': screen.visibleFrame.bottom,
          },
          'scaleFactor': screen.scaleFactor,
        };

    bool isChattyMethod(String methodName) {
      switch (methodName) {
        case kWindowBumpMouse: return true;
      }

      return false;
    }

    rustDeskWinManager.setMethodHandler((call, fromWindowId) async {
      if (!isChattyMethod(call.method)) {
        debugPrint("[Main] call ${call.method} from window $fromWindowId");
      }
      if (call.method == kWindowMainWindowOnTop) {
        windowOnTop(null);
      } else if (call.method == kWindowRefreshCurrentUser) {
        gFFI.userModel.refreshCurrentUser();
      } else if (call.method == kWindowGetScreenList) {
        return jsonEncode(
            (await window_size.getScreenList()).map(screenToMap).toList());
      } else if (call.method == kWindowActionRebuild) {
        reloadCurrentWindow();
      } else if (call.method == kWindowEventShow) {
        await rustDeskWinManager.registerActiveWindow(call.arguments["id"]);
      } else if (call.method == kWindowEventHide) {
        await rustDeskWinManager.unregisterActiveWindow(call.arguments['id']);
      } else if (call.method == kWindowConnect) {
        await connectMainDesktop(
          call.arguments['id'],
          isFileTransfer: call.arguments['isFileTransfer'],
          isViewCamera: call.arguments['isViewCamera'],
          isTerminal: call.arguments['isTerminal'],
          isTcpTunneling: call.arguments['isTcpTunneling'],
          isRDP: call.arguments['isRDP'],
          password: call.arguments['password'],
          forceRelay: call.arguments['forceRelay'],
          connToken: call.arguments['connToken'],
          loginMethod: call.arguments['loginMethod'] ?? '',
        );
      } else if (call.method == kWindowBumpMouse) {
        return RdPlatformChannel.instance.bumpMouse(
          dx: call.arguments['dx'],
          dy: call.arguments['dy']);
      } else if (call.method == kWindowEventMoveTabToNewWindow) {
        final args = call.arguments.split(',');
        int? windowId;
        try {
          windowId = int.parse(args[0]);
        } catch (e) {
          debugPrint("Failed to parse window id '${call.arguments}': $e");
        }
        WindowType? windowType;
        try {
          windowType = WindowType.values.byName(args[3]);
        } catch (e) {
          debugPrint("Failed to parse window type '${call.arguments}': $e");
        }
        if (windowId != null && windowType != null) {
          await rustDeskWinManager.moveTabToNewWindow(
              windowId, args[1], args[2], windowType);
        }
      } else if (call.method == kWindowEventOpenMonitorSession) {
        final args = jsonDecode(call.arguments);
        final windowId = args['window_id'] as int;
        final peerId = args['peer_id'] as String;
        final display = args['display'] as int;
        final displayCount = args['display_count'] as int;
        final windowType = args['window_type'] as int;
        final screenRect = parseParamScreenRect(args);
        await rustDeskWinManager.openMonitorSession(
            windowId, peerId, display, displayCount, screenRect, windowType);
      } else if (call.method == kWindowEventRemoteWindowCoords) {
        final windowId = int.tryParse(call.arguments);
        if (windowId != null) {
          return jsonEncode(
              await rustDeskWinManager.getOtherRemoteWindowCoords(windowId));
        }
      }
    });
    _uniLinksSubscription = listenUniLinks();
    NdChatService.instance.start();
    _onboardingSub = _onboarding.states.listen((s) {
      if (!mounted) return;
      setState(() {
        if (s.phase == OnboardingPhase.joining) _joinFlowOpen = true;
      });
    });

    if (bind.isIncomingOnly()) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        _updateWindowSize();
      });
    }
    WidgetsBinding.instance.addObserver(this);
  }

  _updateWindowSize() {
    RenderObject? renderObject = _childKey.currentContext?.findRenderObject();
    if (renderObject == null) {
      return;
    }
    if (renderObject is RenderBox) {
      // The column sits in HomeLayout's padding: the window needs that too.
      final size = HomeLayout.singleColumnSize(renderObject.size.height);
      if (size != imcomingOnlyHomeSize) {
        imcomingOnlyHomeSize = size;
        _setIncomingOnlyWindowSize(getIncomingOnlyHomeSize());
      }
    }
  }

  /// Sets the window to [size], at most as tall as the screen's work area,
  /// and moves it up or left where it would reach past the work area.
  /// Taller content scrolls inside the window.
  Future<void> _setIncomingOnlyWindowSize(Size size) async {
    window_size.Screen? screen;
    Rect? frame;
    try {
      final info = await window_size.getWindowInfo();
      screen = info.screen;
      frame = info.frame;
    } catch (e) {
      debugPrint('Failed to get the window screen: $e');
    }
    if (screen == null || frame == null) {
      await windowManager.setSize(size);
      return;
    }
    // window_size reports physical pixels.
    final scale = screen.scaleFactor;
    final area = screen.visibleFrame;
    final fitted = Size(size.width, min(size.height, area.height / scale));
    await windowManager.setSize(fitted);
    final w = fitted.width * scale;
    final h = fitted.height * scale;
    final left = max(area.left, min(frame.left, area.right - w));
    final top = max(area.top, min(frame.top, area.bottom - h));
    if (left != frame.left || top != frame.top) {
      await windowManager.setPosition(Offset(left, top),
          ignoreDevicePixelRatio: true);
    }
  }

  @override
  void dispose() {
    _genericServerController.dispose();
    _uniLinksSubscription?.cancel();
    _onboardingSub?.cancel();
    Get.delete<RxBool>(tag: 'stop-service');
    _updateTimer?.cancel();
    WidgetsBinding.instance.removeObserver(this);
    super.dispose();
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    super.didChangeAppLifecycleState(state);
    if (state == AppLifecycleState.resumed) {
      _readPasswordNotice();
      shouldBeBlocked(_block, canBeBlocked);
    }
  }
}

void setPasswordDialog({VoidCallback? notEmptyCallback}) async {
  // The scam warning before the first permanent password (desktop)
  if (isDesktop && !await scamWarningBeforePassword()) return;
  final localPasswordSet =
      (await bind.mainGetCommon(key: "local-permanent-password-set")) == "true";
  final permanentPasswordSet =
      (await bind.mainGetCommon(key: "permanent-password-set")) == "true";
  final minLength = permanentPasswordMinLength(
      await bind.mainGetCommon(key: "permanent-password-min-len"));
  gFFI.dialogManager.show(setPasswordDialogBuilder(
    localPasswordSet: localPasswordSet,
    presetPassword: permanentPasswordSet && !localPasswordSet,
    minLength: minLength,
    maxLength: bind.mainMaxEncryptLen(),
    setPassword: (password) =>
        bind.mainSetPermanentPasswordWithResult(password: password),
    notEmptyCallback: notEmptyCallback,
  ));
}

/// The Set Password dialog for the permanent password. A new password needs
/// [minLength] characters (the Rust side's PERMANENT_PASSWORD_MIN_LEN) and
/// the other [permanentPasswordRules]; [setPassword] stores it, "" removes
/// it.
DialogBuilder setPasswordDialogBuilder({
  required bool localPasswordSet,
  required bool presetPassword,
  required int minLength,
  required int maxLength,
  required Future<bool> Function(String password) setPassword,
  VoidCallback? notEmptyCallback,
}) {
  final p0 = TextEditingController(text: "");
  final p1 = TextEditingController(text: "");
  var errMsg0 = "";
  var errMsg1 = "";
  var canSubmit = false;
  final RxString rxPass = "".obs;
  final rules = permanentPasswordRules(minLength);
  final statusTip = localPasswordSet
      ? translate('password-hidden-tip')
      : (presetPassword ? translate('preset-password-in-use-tip') : '');
  final showStatusTipOnMobile =
      statusTip.isNotEmpty && !isDesktop && !isWebDesktop;

  return (setState, close, context) {
    updateCanSubmit() {
      canSubmit = p0.text.trim().isNotEmpty || p1.text.trim().isNotEmpty;
    }

    submit() async {
      if (!canSubmit) {
        return;
      }
      setState(() {
        errMsg0 = "";
        errMsg1 = "";
      });
      final pass = p0.text.trim();
      if (pass.isNotEmpty) {
        if (!MinCharactersValidationRule(minLength).validate(pass)) {
          setState(() {
            errMsg0 = tr('nd-password-too-short', [minLength]);
          });
          return;
        }
        final Iterable violations = rules.where((r) => !r.validate(pass));
        if (violations.isNotEmpty) {
          setState(() {
            errMsg0 =
                '${translate('Prompt')}: ${violations.map((r) => r.name).join(', ')}';
          });
          return;
        }
      }
      if (p1.text.trim() != pass) {
        setState(() {
          errMsg1 =
              '${translate('Prompt')}: ${translate("The confirmation is not identical.")}';
        });
        return;
      }
      final ok = await setPassword(pass);
      if (!ok) {
        setState(() {
          errMsg0 = '${translate('Prompt')}: ${translate("Failed")}';
        });
        return;
      }
      if (pass.isNotEmpty) {
        notEmptyCallback?.call();
      }
      close();
    }

    return CustomAlertDialog(
      title: Row(
        mainAxisAlignment: MainAxisAlignment.center,
        children: [
          Icon(NdIcons.password, color: context.nd.accent),
          Text(translate("Set Password")).paddingOnly(left: 10),
        ],
      ),
      content: ConstrainedBox(
        constraints: const BoxConstraints(minWidth: 500),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            SizedBox(
              height: showStatusTipOnMobile ? 0.0 : 6.0,
            ),
            Row(
              children: [
                Expanded(
                  child: TextField(
                    obscureText: true,
                    decoration: InputDecoration(
                        labelText: translate('Password'),
                        errorText: errMsg0.isNotEmpty ? errMsg0 : null),
                    controller: p0,
                    autofocus: true,
                    onChanged: (value) {
                      rxPass.value = value.trim();
                      setState(() {
                        errMsg0 = '';
                        updateCanSubmit();
                      });
                    },
                    maxLength: maxLength,
                  ).workaroundFreezeLinuxMint(),
                ),
              ],
            ),
            Row(
              children: [
                Expanded(child: PasswordStrengthIndicator(password: rxPass)),
              ],
            ).marginOnly(top: 2, bottom: showStatusTipOnMobile ? 2 : 8),
            SizedBox(
              height: showStatusTipOnMobile ? 0.0 : 8.0,
            ),
            Row(
              children: [
                Expanded(
                  child: TextField(
                    obscureText: true,
                    decoration: InputDecoration(
                        labelText: translate('Confirmation'),
                        errorText: errMsg1.isNotEmpty ? errMsg1 : null),
                    controller: p1,
                    onChanged: (value) {
                      setState(() {
                        errMsg1 = '';
                        updateCanSubmit();
                      });
                    },
                    maxLength: maxLength,
                  ).workaroundFreezeLinuxMint(),
                ),
              ],
            ),
            if (statusTip.isNotEmpty)
              Row(
                children: [
                  Icon(NdIcons.info, color: context.nd.warning, size: 18)
                      .marginOnly(right: 6),
                  Expanded(
                      child: Text(
                    statusTip,
                    style: const TextStyle(fontSize: 13, height: 1.1),
                  ))
                ],
              ).marginOnly(top: 6, bottom: 2),
            SizedBox(
              height: showStatusTipOnMobile ? 0.0 : 8.0,
            ),
            Obx(() => Wrap(
                  runSpacing: showStatusTipOnMobile ? 2.0 : 8.0,
                  spacing: 4,
                  children: rules.map((e) {
                    var checked = e.validate(rxPass.value.trim());
                    return Chip(
                        label: Text(
                          e.name,
                          style: TextStyle(
                              color: checked
                                  ? context.nd.success
                                  : context.nd.danger),
                        ),
                        backgroundColor: checked
                            ? context.nd.noticeBg(context.nd.success)
                            : context.nd.noticeBg(context.nd.danger));
                  }).toList(),
                ))
          ],
        ),
      ),
      actions: (() {
        final cancelButton = dialogButton(
          "Cancel",
          icon: Icon(NdIcons.close),
          onPressed: close,
          isOutline: true,
        );
        final removeButton = dialogButton(
          "Remove",
          icon: Icon(NdIcons.delete),
          onPressed: () async {
            setState(() {
              errMsg0 = "";
              errMsg1 = "";
            });
            final ok = await setPassword("");
            if (!ok) {
              setState(() {
                errMsg0 = '${translate('Prompt')}: ${translate("Failed")}';
              });
              return;
            }
            close();
          },
          buttonStyle: ButtonStyle(
              backgroundColor: WidgetStatePropertyAll(context.nd.danger)),
        );
        final okButton = dialogButton(
          "OK",
          icon: Icon(NdIcons.check),
          onPressed: canSubmit ? submit : null,
        );
        if (!isDesktop && !isWebDesktop && localPasswordSet) {
          return [
            Align(
              alignment: Alignment.centerRight,
              child: FittedBox(
                fit: BoxFit.scaleDown,
                alignment: Alignment.centerRight,
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    cancelButton,
                    const SizedBox(width: 4),
                    removeButton,
                    const SizedBox(width: 4),
                    okButton,
                  ],
                ),
              ),
            ),
          ];
        }
        return [
          cancelButton,
          if (localPasswordSet) removeButton,
          okButton,
        ];
      })(),
      onSubmit: canSubmit ? submit : null,
      onCancel: close,
    );
  };
}

/// A macOS permission Home asks for.
enum MacPermission { screenRecording, accessibility, inputMonitoring }

/// The macOS permission Home asks for next, or null when none is missing.
/// Screen recording and accessibility let others see and use this Mac, so
/// an outgoing-only app needs neither. Input monitoring is for your own
/// keyboard in sessions to other computers, so the Companion, which only
/// takes connections, never needs it. The checks run in this order and
/// only as far as needed.
MacPermission? macPermissionToAsk({
  required bool outgoingOnly,
  required bool incomingOnly,
  required bool Function() screenRecording,
  required bool Function() accessibility,
  required bool Function() inputMonitoring,
}) {
  if (!outgoingOnly && !screenRecording()) return MacPermission.screenRecording;
  if (!outgoingOnly && !accessibility()) return MacPermission.accessibility;
  if (!incomingOnly && !inputMonitoring()) return MacPermission.inputMonitoring;
  return null;
}
