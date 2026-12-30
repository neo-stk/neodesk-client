// The Companion's main window (main.dart runCompanionApp): the setup of a
// Companion without a server, then the home window with Get help, Messages
// and My tickets, the company's name and logo from
// the server's branding, and the bridge to the process that keeps the
// device token (src/nd_tickets.rs, src/nd_screenshot.rs).

import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/app_activity.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/branding_logo.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/common/widgets/nd/isolation_notice.dart';
import 'package:flutter_hbb/common/widgets/nd/locks_left_notice.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/common/widgets/powered_by_badge.dart';
import 'package:flutter_hbb/desktop/pages/desktop_home_page.dart'
    show MacPermission, macPermissionToAsk;
import 'package:flutter_hbb/models/nd_chat_bridge.dart';
import 'package:flutter_hbb/models/nd_chat_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:get/get.dart';
import 'package:window_manager/window_manager.dart';

import 'companion_home.dart';
import 'companion_install_notice.dart';
import 'companion_links.dart';
import 'companion_move.dart';
import 'companion_session.dart';
import 'companion_service_notice.dart';
import 'companion_setup.dart';
import 'tickets_model.dart';
import 'tickets_view.dart';

/// The window opens in portrait, like the quick support window and a chat:
/// every page is one column. Made wider than [kCompanionWideAt] it gets the
/// side bar.
const kCompanionWindowSize = Size(440, 640);
const kCompanionWindowMinSize = Size(380, 520);

/// The ticket requests and the notifications through the client core.
class BridgeCompanionBackend implements CompanionBackend {
  @override
  Future<NdTicketAnswer> request(String method, String path,
      [Map<String, Object?>? body]) async {
    final request = jsonEncode({
      'method': method,
      'path': path,
      if (body != null) 'body': jsonEncode(body),
    });
    final answer = await bind.mainGetCommon(key: 'nd-tickets-request:$request');
    try {
      final v = jsonDecode(answer) as Map<String, dynamic>;
      return NdTicketAnswer(v['status'] is int ? v['status'] as int : 0,
          v['body'] is String ? v['body'] as String : '');
    } catch (_) {
      return const NdTicketAnswer(0, '');
    }
  }

  @override
  Future<int> download(String path, String to) async {
    final answer = await bind.mainGetCommon(
        key: 'nd-tickets-download:${jsonEncode({'path': path, 'to': to})}');
    try {
      final v = jsonDecode(answer) as Map<String, dynamic>;
      return v['status'] is int ? v['status'] as int : 0;
    } catch (_) {
      return 0;
    }
  }

  @override
  Future<Map<String, String>> about() async {
    try {
      final v = jsonDecode(await bind.mainGetCommon(key: 'nd-tickets-about'))
          as Map<String, dynamic>;
      return {
        for (final k in ['reporter', 'os'])
          if (v[k] is String) k: v[k] as String,
      };
    } catch (_) {
      return const {};
    }
  }

  @override
  void notify(String title, String body, String link) =>
      NdChatService.instance.notifyWith(title, body, link);
}

/// A picture of the screen without this window on it: the window hides,
/// the core reads the main screen, the window comes back. Null when no
/// picture could be taken.
Future<({String path, int size})?> takeScreenshotHidden() async {
  try {
    await windowManager.hide();
    // Windows fades a window out; wait until it is gone from the screen
    await Future<void>.delayed(const Duration(milliseconds: 450));
    final answer = await bind.mainGetCommon(key: 'nd-screenshot');
    final v = jsonDecode(answer) as Map<String, dynamic>;
    final path = v['path'];
    final size = v['size'];
    if (path is String && path.isNotEmpty && size is int) {
      return (path: path, size: size);
    }
    return null;
  } catch (e) {
    debugPrint('screenshot: $e');
    return null;
  } finally {
    await windowManager.show();
    await windowManager.focus();
  }
}

class CompanionWindow extends StatefulWidget {
  const CompanionWindow({super.key, required this.onboarding});
  final OnboardingService onboarding;

  @override
  State<CompanionWindow> createState() => _CompanionWindowState();
}

class _CompanionWindowState extends State<CompanionWindow> with WindowListener {
  final router = CompanionRouter();
  late final tickets = NdTicketsModel(
    backend: BridgeCompanionBackend(),
    noteTitle: tr('nd-rcv-note-ticket'),
    noteBody: tr('nd-rcv-note-ticket-body'),
  );
  late final _move = CompanionMove(
    offered: (link) => bind.mainGetCommon(key: 'nd-offered-invite:$link'),
    end: (invite) =>
        bind.mainSetCommon(key: 'nd-offered-invite-end', value: invite),
    join: widget.onboarding.redeemJoin,
    toFront: () => windowOnTop(null),
  );
  NdChatService get _chat => NdChatService.instance;
  bool _maximized = false;

  @override
  void initState() {
    super.initState();
    windowManager.addListener(this);
    windowManager.setPreventClose(true);
    windowManager.isMaximized().then(_setMaximized);
    ndCompanionOpen = _open;
    ndCompanionJoin = _move.open;
    _chat.openLink = _open;
    _chat.model.onOtherFrame = (frame) {
      tickets.othersNotify = _chat.model.othersNotify;
      tickets.onFrame(frame);
    };
    _chat.start();
    tickets.load();
  }

  @override
  void dispose() {
    windowManager.removeListener(this);
    tickets.dispose();
    super.dispose();
  }

  /// Opens a page of the home window and brings it up.
  void _open(String page) {
    router.open(page);
    windowOnTop(null);
  }

  /// Windows asks for an administrator, who then sees the server and its key.
  Future<void> _allow() async {
    await bind.mainGetCommon(key: 'nd-server-allow');
  }

  void _setMaximized(bool maximized) {
    if (mounted) setState(() => _maximized = maximized);
  }

  @override
  void onWindowMaximize() => _setMaximized(true);

  @override
  void onWindowUnmaximize() => _setMaximized(false);

  @override
  void onWindowClose() async {
    await windowManager.setPreventClose(false);
    await windowManager.destroy();
    exit(0);
  }

  Future<List<NdTicketLocalFile>> _pickFiles() async {
    final result = await FilePicker.platform.pickFiles(allowMultiple: true);
    if (result == null) return const [];
    return [
      for (final f in result.files)
        if (f.path != null) NdTicketLocalFile(f.path!, f.size)
    ];
  }

  Future<String?> _saveFile(NdTicketFile file) async {
    final path = await FilePicker.platform.saveFile(
        fileName: file.name, dialogTitle: tr('nd-chat-download', [file.name]));
    if (path == null) return '';
    return await tickets.save(file, path) ? path : null;
  }

  Widget? _logo() => brandingSquareMark(BrandingModel.current,
      cacheKeyPrefix: 'branding-rcv', size: 18);

  @override
  Widget build(BuildContext context) {
    return Obx(() {
      final company = BrandingModel.current.companyName.value.trim();
      return NdWindowFrame(
        titleBar: GestureDetector(
          onPanStart: (_) => windowManager.startDragging(),
          child: NdTitleBar(
            height: 36,
            brand: company.isNotEmpty
                ? NdTitleBrand(
                    serverName: company,
                    serverHost: companionServerHost(
                        bind.mainGetOptionSync(key: 'neodesk-console'),
                        bind.mainGetOptionSync(key: 'custom-rendezvous-server')),
                    serverLogo: _logo())
                : const NdTitleBrand(title: 'NeoDesk Companion'),
            controls: NdWindowControls(
              height: 36,
              maximized: _maximized,
              onMinimize: () => windowManager.minimize(),
              onMaximize: () async {
                if (await windowManager.isMaximized()) {
                  await windowManager.unmaximize();
                } else {
                  await windowManager.maximize();
                }
              },
              onClose: onWindowClose,
            ),
          ),
        ),
        child: CompanionSetup(
          service: widget.onboarding,
          logo: _logo(),
          onJoined: () {
            tickets.load();
            // The device now has a token, so connect Messages at once instead
            // of waiting out the no-token recheck (#587).
            _chat.model.reconnectNow();
          },
          onAllow: _allow,
          child: CompanionSession(
          service: widget.onboarding,
          logo: _logo(),
          poweredBy: poweredByBadge(form: NdPoweredByForm.compact),
          window: CompanionWindowActions(
            toFront: () => windowOnTop(null),
            hide: () => windowManager.hide(),
            show: () async {
              await windowManager.show();
              await windowManager.focus();
            },
          ),
          home: CompanionHome(
          router: router,
          onAllow: _allow,
          onboarding: widget.onboarding,
          chat: _chat.model,
          company: company,
          poweredBy: poweredByBadge(),
          poweredByCompact: poweredByBadge(form: NdPoweredByForm.compact),
          sharedUse: () => (
            idle: appActivityShownOn(
                bind.mainGetOptionSync(key: kOptionShareIdleTime)),
            apps: appActivityShownOn(
                bind.mainGetOptionSync(key: kOptionShareAppActivity)),
          ),
          notice: CompanionNotices(
            onboarding: widget.onboarding,
            justInstalled:
                bind.mainGetLocalOption(key: kOptionJustInstalled) == 'Y',
            onInstalledSeen: () =>
                bind.mainSetLocalOption(key: kOptionJustInstalled, value: ''),
            onOpen: () =>
                bind.mainSetCommon(key: 'nd-open-installed', value: ''),
            more: [
              // While the device's IT isolates this computer
              IsolationNotice(
                read: () =>
                    bind.mainGetOptionSync(key: kOptionNdIsolationNote),
                translate: translate,
              ),
              LocksLeftNotice(
                read: () => bind.mainGetOptionSync(key: kOptionNdLocksLeft),
                readProxy: () =>
                    bind.mainGetOptionSync(key: kOptionNdInstallProxy),
                onClose: () async {
                  await bind.mainSetOption(key: kOptionNdLocksLeft, value: '');
                  await bind.mainSetOption(
                      key: kOptionNdInstallProxy, value: '');
                },
                translate: translate,
                padding: const EdgeInsets.fromLTRB(16, 12, 16, 0),
              ),
              if (isMacOS)
                CompanionPermissionNotice<MacPermission>(
                  missing: () => macPermissionToAsk(
                    outgoingOnly: false,
                    incomingOnly: true,
                    screenRecording: () =>
                        bind.mainIsCanScreenRecording(prompt: false),
                    accessibility: () =>
                        bind.mainIsProcessTrusted(prompt: false),
                    inputMonitoring: () => true,
                  ),
                  textOf: (p) => translate(p == MacPermission.screenRecording
                      ? 'nd-home-perm-screen'
                      : 'nd-home-perm-accessibility'),
                  action: translate('nd-home-open-system-settings'),
                  ask: (p) => p == MacPermission.screenRecording
                      ? bind.mainIsCanScreenRecording(prompt: true)
                      : bind.mainIsProcessTrusted(prompt: true),
                ),
              if (isMacOS && bind.mainIsInstalled())
                CompanionServiceNotice(
                  text: translate('nd-companion-daemon'),
                  action: translate('Install'),
                  installed: () => bind.mainIsInstalledDaemon(prompt: false),
                  install: () => bind.mainIsInstalledDaemon(prompt: true),
                ),
              if (isMacOS && bind.mainIsInstalled())
                CompanionServiceNotice(
                  text: translate('nd-companion-manage'),
                  action: translate('nd-allow'),
                  installed: () =>
                      bind.mainGetCommonSync(key: 'nd-mac-unmanaged') != 'true',
                  install: () => bind.mainIsInstalledDaemon(prompt: true),
                  poll: const Duration(seconds: 5),
                ),
            ],
          ),
          messages: (_) => _chat.page(
            showClose: false,
            screenshot: () async {
              final p = await takeScreenshotHidden();
              return p == null ? null : NdChatLocalFile(p.path, p.size);
            },
          ),
          tickets: tickets,
          ticketActions: NdTicketActions(
            pickFiles: _pickFiles,
            saveFile: _saveFile,
            screenshot: () async {
              final p = await takeScreenshotHidden();
              return p == null ? null : NdTicketLocalFile(p.path, p.size);
            },
          ),
          ),
          ),
        ),
      );
    });
  }
}

/// The host of the Companion's server for the title bar, next to the
/// company's name: the console address the Companion was installed for, or
/// its ID server, never a name from the branding.
String companionServerHost(String console, String idServer) =>
    serverHostOf(console.trim().isNotEmpty ? console : idServer);
