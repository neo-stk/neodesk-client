import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/app_activity.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/settings/pair_errors.dart';
import 'package:flutter_hbb/desktop/pages/settings/server_status.dart';
import 'package:flutter_hbb/desktop/pages/settings/settings_index.dart';
import 'package:flutter_hbb/desktop/pages/settings/settings_widgets.dart';
import 'package:flutter_hbb/onboarding/onboarding_flow.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_hbb/onboarding/setup_by_hand.dart'
    show addressErrorText;

import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/audio_input.dart';
import 'package:flutter_hbb/common/widgets/branding_logo.dart';
import 'package:flutter_hbb/common/widgets/setting_widgets.dart';
import 'package:flutter_hbb/common/widgets/scam_warning.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/desktop_home_page.dart';
import 'package:flutter_hbb/desktop/pages/desktop_tab_page.dart';
import 'package:flutter_hbb/desktop/widgets/remote_toolbar.dart';
import 'package:flutter_hbb/desktop/widgets/update_check.dart';
import 'package:flutter_hbb/desktop/widgets/update_progress.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/common/widgets/powered_by_badge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/printer_model.dart';
import 'package:flutter_hbb/models/server_model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:get/get.dart';
import 'package:provider/provider.dart';
import 'package:url_launcher/url_launcher.dart';
import 'package:url_launcher/url_launcher_string.dart';
import 'package:window_manager/window_manager.dart';

import '../../common/widgets/dialog.dart';
import '../../common/widgets/login.dart';

const double _kCardLeftMargin = 15;
const double _kContentHMargin = 15;
const double _kCheckBoxLeftMargin = 10;
const double _kContentFontSize = 15;
const String _kSettingPageControllerTag = 'settingPageController';
const String _kSettingPageTabKeyTag = 'settingPageTabKey';

enum SettingsTabKey {
  general,
  safety,
  network,
  display,
  account,
  printer,
  branding,
  about,
}

class DesktopSettingPage extends StatefulWidget {
  final SettingsTabKey initialTabkey;
  static final List<SettingsTabKey> tabKeys = [
    if (bind.mainGetBuildinOption(key: kOptionHideGeneralSetting) != 'Y')
      SettingsTabKey.general,
    if (!isWeb &&
        !bind.isOutgoingOnly() &&
        !bind.isDisableSettings() &&
        bind.mainGetBuildinOption(key: kOptionHideSecuritySetting) != 'Y')
      SettingsTabKey.safety,
    if (!bind.isDisableSettings() &&
        bind.mainGetBuildinOption(key: kOptionHideNetworkSetting) != 'Y')
      SettingsTabKey.network,
    // Advanced holds the session defaults, printing and branding.
    SettingsTabKey.display,
    SettingsTabKey.about,
  ];

  /// Where the old tabs live now: Account is in General, Printer and
  /// Branding in Advanced.
  static SettingsTabKey groupOf(SettingsTabKey key) {
    switch (key) {
      case SettingsTabKey.account:
        return SettingsTabKey.general;
      case SettingsTabKey.printer:
      case SettingsTabKey.branding:
        return SettingsTabKey.display;
      default:
        return key;
    }
  }

  DesktopSettingPage({Key? key, required this.initialTabkey}) : super(key: key);

  @override
  State<DesktopSettingPage> createState() =>
      _DesktopSettingPageState(initialTabkey);

  static void switch2page(SettingsTabKey page) {
    page = groupOf(page);
    try {
      int index = tabKeys.indexOf(page);
      if (index == -1) {
        return;
      }
      if (Get.isRegistered<PageController>(tag: _kSettingPageControllerTag) &&
          Get.isRegistered<Rx<SettingsTabKey>>(tag: _kSettingPageTabKeyTag)) {
        DesktopTabPage.onAddSetting(initialPage: page);
        PageController controller =
            Get.find<PageController>(tag: _kSettingPageControllerTag);
        Rx<SettingsTabKey> selected =
            Get.find<Rx<SettingsTabKey>>(tag: _kSettingPageTabKeyTag);
        selected.value = page;
        controller.jumpToPage(index);
      } else {
        DesktopTabPage.onAddSetting(initialPage: page);
      }
    } catch (e) {
      debugPrintStack(label: '$e');
    }
  }
}

class _DesktopSettingPageState extends State<DesktopSettingPage>
    with
        TickerProviderStateMixin,
        AutomaticKeepAliveClientMixin,
        WidgetsBindingObserver {
  late PageController controller;
  late Rx<SettingsTabKey> selectedTab;

  @override
  bool get wantKeepAlive => true;

  final RxBool _block = false.obs;
  final RxBool _canBeBlocked = false.obs;
  Timer? _videoConnTimer;

  _DesktopSettingPageState(SettingsTabKey initialTabkey) {
    var initialIndex = DesktopSettingPage.tabKeys
        .indexOf(DesktopSettingPage.groupOf(initialTabkey));
    if (initialIndex == -1) {
      initialIndex = 0;
    }
    selectedTab = DesktopSettingPage.tabKeys[initialIndex].obs;
    Get.put<Rx<SettingsTabKey>>(selectedTab, tag: _kSettingPageTabKeyTag);
    controller = PageController(initialPage: initialIndex);
    Get.put<PageController>(controller, tag: _kSettingPageControllerTag);
    controller.addListener(() {
      if (controller.page != null) {
        int page = controller.page!.toInt();
        if (page < DesktopSettingPage.tabKeys.length) {
          selectedTab.value = DesktopSettingPage.tabKeys[page];
        }
      }
    });
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    super.didChangeAppLifecycleState(state);
    if (state == AppLifecycleState.resumed) {
      shouldBeBlocked(_block, canBeBlocked);
    }
  }

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    _videoConnTimer =
        periodic_immediate(Duration(milliseconds: 1000), () async {
      if (!mounted) {
        return;
      }
      final blocked = await canBeBlocked();
      if (!mounted) {
        return;
      }
      _canBeBlocked.value = blocked;
    });
  }

  @override
  void dispose() {
    _videoConnTimer?.cancel();
    WidgetsBinding.instance.removeObserver(this);
    Get.delete<PageController>(tag: _kSettingPageControllerTag);
    Get.delete<Rx<SettingsTabKey>>(tag: _kSettingPageTabKeyTag);
    // Get.delete does not dispose a plain ChangeNotifier.
    controller.dispose();
    super.dispose();
  }

  final _search = TextEditingController();
  final _query = ''.obs;

  /// Whether a permanent password is set, for its search hit; read when a
  /// search starts.
  final _passwordSet = false.obs;

  void _onSearch(String v) {
    if (_query.value.isEmpty && v.isNotEmpty) {
      bind
          .mainGetCommon(key: 'permanent-password-set')
          .then((s) => _passwordSet.value = s == 'true');
    }
    _query.value = v;
  }

  /// This computer, as the settings index names systems (L465).
  SettingsSystem get _system => SettingsSystem(
        os: isWindows ? 'windows' : (isMacOS ? 'macos' : 'linux'),
        installed: !isWeb && bind.mainIsInstalled(),
        wayland: isLinux && bind.mainCurrentIsWayland(),
      );

  String _groupLabel(SettingsTabKey key) {
    switch (key) {
      case SettingsTabKey.general:
        return tr('nd-set-general');
      case SettingsTabKey.safety:
        return tr('nd-set-security');
      case SettingsTabKey.network:
        return tr('nd-set-server');
      case SettingsTabKey.display:
        return tr('nd-set-advanced');
      default:
        return tr('nd-set-about');
    }
  }

  SettingsTabKey? _keyOfGroup(String group) {
    switch (group) {
      case 'general':
        return SettingsTabKey.general;
      case 'security':
        return SettingsTabKey.safety;
      case 'server':
        return SettingsTabKey.network;
      default:
        return SettingsTabKey.display;
    }
  }

  void _select(SettingsTabKey key) {
    final index = DesktopSettingPage.tabKeys.indexOf(key);
    if (index == -1) return;
    _search.clear();
    _query.value = '';
    selectedTab.value = key;
    controller.jumpToPage(index);
  }

  List<Widget> _children() {
    final children = List<Widget>.empty(growable: true);
    for (final tab in DesktopSettingPage.tabKeys) {
      switch (tab) {
        case SettingsTabKey.general:
          children.add(SettingsGroupPage(
            title: tr('nd-set-general'),
            lead: tr('nd-set-general-lead'),
            children: [
              const _General(part: _GeneralPart.general),
              if (!bind.isDisableAccount()) const _Account(),
              const _General(part: _GeneralPart.recording),
            ],
          ));
          break;
        case SettingsTabKey.safety:
          children.add(SettingsGroupPage(
            title: tr('nd-set-security'),
            lead: tr('nd-set-security-lead'),
            children: const [_Safety()],
          ));
          break;
        case SettingsTabKey.network:
          children.add(const ServerGroupPage(child: _Network()));
          break;
        case SettingsTabKey.display:
          final showPrinter = isWindows &&
              !bind.isDisableSettings() &&
              bind.mainGetBuildinOption(
                      key: kOptionHideRemotePrinterSetting) !=
                  'Y';
          children.add(SettingsGroupPage(
            title: tr('nd-set-advanced'),
            lead: tr('nd-set-advanced-lead'),
            children: [
              if (!bind.isIncomingOnly()) const DesktopDisplaySettings(),
              const _General(part: _GeneralPart.toolbar),
              const _General(part: _GeneralPart.thisComputer),
              const _General(part: _GeneralPart.network),
              const _General(part: _GeneralPart.drawing),
              if (showPrinter) const _Printer(),
              if (!bind.isDisableSettings()) const _Branding(),
            ],
          ));
          break;
        default:
          children.add(const _About());
      }
    }
    return children;
  }

  List<SettingsSearchHit> _hits(String q) {
    final query = q.trim().toLowerCase();
    final hits = <SettingsSearchHit>[];
    final system = _system;
    final recordingsFolder =
        isWeb ? '' : bind.mainVideoSaveDirectory(root: false);
    for (final e in kSettingsIndex) {
      final key = _keyOfGroup(e.group);
      if (key == null || !DesktopSettingPage.tabKeys.contains(key)) continue;
      if (!settingsEntryShows(e, system)) continue;
      final label = translate(e.label);
      final desc = settingsEntryText(e,
          permanentPasswordSet: _passwordSet.value,
          translate: translate,
          recordingsFolder: recordingsFolder);
      if (!label.toLowerCase().contains(query) &&
          !desc.toLowerCase().contains(query)) {
        continue;
      }
      hits.add(SettingsSearchHit(
        label: label,
        description: desc,
        path: '${_groupLabel(key)}, ${translate(e.section)}',
        onTap: () => _select(key),
      ));
    }
    return hits;
  }

  Widget _buildBlock({required List<Widget> children}) {
    // check both mouseMoveTime and videoConnCount
    return Obx(() {
      final videoConnBlock =
          _canBeBlocked.value && stateGlobal.videoConnCount > 0;
      return Stack(children: [
        buildRemoteBlock(
          block: _block,
          mask: false,
          use: canBeBlocked,
          child: preventMouseKeyBuilder(
            child: Row(children: children),
            block: videoConnBlock,
          ),
        ),
        if (videoConnBlock) Container(color: context.nd.scrim)
      ]);
    });
  }

  @override
  Widget build(BuildContext context) {
    super.build(context);
    final nav = Obx(() => SettingsNav<SettingsTabKey>(
          items: [
            for (final k in DesktopSettingPage.tabKeys)
              SettingsNavItem(k, _groupLabel(k),
                  dividerBefore: k == SettingsTabKey.about),
          ],
          value: _query.value.isEmpty ? selectedTab.value : null,
          onChanged: _select,
          search: NdSearchField(
            placeholder: tr('nd-set-search'),
            controller: _search,
            height: 32,
            onChanged: _onSearch,
          ),
        ));
    return Scaffold(
      backgroundColor: context.nd.bg,
      body: _buildBlock(
        children: <Widget>[
          if (isWeb)
            IconButton(
              onPressed: () {
                if (Navigator.canPop(context)) Navigator.pop(context);
              },
              icon: Icon(NdIcons.arrowBack),
            ),
          nav,
          Expanded(
            child: Container(
              color: context.nd.bg,
              child: Obx(() => SettingsContent(
                    searching: _query.value.isNotEmpty,
                    pages: PageView(
                      controller: controller,
                      physics: NeverScrollableScrollPhysics(),
                      children: _children(),
                    ),
                    results: _query.value.isEmpty
                        ? const SizedBox.shrink()
                        : SettingsSearchResults(
                            query: _query.value, hits: _hits(_query.value)),
                  )),
            ),
          )
        ],
      ),
    );
  }
}

//#region pages

/// The Server page: its title and lead over [child]. The lead says an
/// invite set the server up once a join did; it is read again when a join
/// or a hand setup saves the server, also right after Join a server here.
class ServerGroupPage extends StatelessWidget {
  const ServerGroupPage(
      {super.key, required this.child, this.readConsole = _console});

  final Widget child;

  /// The console of the last join (the option neodesk-console).
  final String Function() readConsole;

  static String _console() => bind.mainGetOptionSync(key: 'neodesk-console');

  @override
  Widget build(BuildContext context) {
    return Obx(() {
      serverSettingsSaved.value;
      return SettingsGroupPage(
        title: tr('nd-set-server'),
        lead: serverPageLead(readConsole()),
        children: [child],
      );
    });
  }
}

/// Which part of today's General tab to show; the settings now live in
/// General and Advanced.
enum _GeneralPart { general, recording, toolbar, thisComputer, network, drawing }

class _General extends StatefulWidget {
  final _GeneralPart part;
  const _General({Key? key, this.part = _GeneralPart.general})
      : super(key: key);

  @override
  State<_General> createState() => _GeneralState();
}

class _GeneralState extends State<_General> {
  final RxBool serviceStop =
      isWeb ? RxBool(false) : Get.find<RxBool>(tag: 'stop-service');
  RxBool serviceBtnEnabled = true.obs;
  final GlobalKey _minToolbarOptionKey = GlobalKey();

  @override
  Widget build(BuildContext context) {
    final incomingOnly = bind.isIncomingOnly();
    final outgoingOnly = bind.isOutgoingOnly();
    final children = <Widget>[];
    switch (widget.part) {
      case _GeneralPart.general:
        children.add(_Card(title: 'nd-sec-language-and-look', children: [
          SettingsRow(
            label: translate('Language'),
            description: translateOrNull('nd-desc:Language'),
            control: language(),
          ),
          theme(),
        ]));
        final updatable = isUpdatableBuild();
        final updates = <Widget>[
          if (updatable)
            _OptionCheckBox(context, 'Check for software update on startup',
                kOptionEnableCheckUpdate,
                isServer: false),
          if (updatable)
            _OptionCheckBox(context, 'nd-update-beta', kOptionUpdateChannel,
                optGetter: () =>
                    bind.mainGetCommonSync(key: 'nd-update-channel') == 'beta',
                optSetter: (key, beta) async {
                  await bind.mainSetOption(
                      key: key, value: beta ? 'beta' : 'stable');
                  // The notice of a release candidate goes with Beta
                  final result = UpdateCheckResult.parse(
                      await bind.mainGetCommon(key: 'nd-update-check'));
                  stateGlobal.updateUrl.value =
                      result.noticeUrl(stateGlobal.updateUrl.value);
                }),
          if (updatable &&
              ((isWindows && bind.mainIsInstalled()) ||
                  (isMacOS &&
                      bind.mainIsInstalled() &&
                      bind.mainIsInstalledDaemon(prompt: false))))
            // On unless set to N, unlike other allow- options (updater.rs).
            _OptionCheckBox(context, 'Auto update', kOptionAllowAutoUpdate,
                isServer: true,
                optGetter: () =>
                    bind.mainGetOptionSync(key: kOptionAllowAutoUpdate) != 'N',
                optSetter: (key, on) =>
                    bind.mainSetOption(key: key, value: on ? 'Y' : 'N')),
        ];
        if (updates.isNotEmpty) {
          children.add(_Card(title: 'nd-sec-updates', children: updates));
        }
        if (!incomingOnly) {
          children.add(_Card(title: 'nd-sec-sessions-you-start', children: [
            if (!isWeb && isWindows)
              _OptionCheckBox(context, 'Enable Unicode input',
                  kOptionAllowUnicodeInput,
                  isServer: false,
                  extra: Tooltip(
                    message: translate('unicode-input-tip'),
                    child: const Icon(NdIcons.info),
                  )),
            if (!isWeb)
              _OptionCheckBox(context, 'Open connection in new tab',
                  kOptionOpenNewConnInTabs,
                  isServer: false),
            if (!isWeb)
              _OptionCheckBox(context, 'Confirm before closing multiple tabs',
                  kOptionEnableConfirmClosingTabs,
                  isServer: false),
            _OptionCheckBox(context, 'keep-awake-during-outgoing-sessions-label',
                kOptionKeepAwakeDuringOutgoingSessions,
                isServer: false),
          ]));
        }
        break;
      case _GeneralPart.recording:
        if (!isWeb) children.add(record(context));
        break;
      case _GeneralPart.toolbar:
        if (incomingOnly) break;
        children.add(_Card(title: 'nd-sec-toolbar', children: [
          _OptionCheckBox(
            context,
            'allow-remote-toolbar-docking-any-edge',
            kOptionAllowMultiEdgeToolbarDock,
            isServer: false,
            update: (_) => reloadAllWindows(),
          ),
          _OptionCheckBox(
            context,
            'Show monitor switch button on the main toolbar',
            kOptionAllowMonitorSwitchMainToolbar,
            isServer: false,
            update: (enabled) async {
              if (!enabled) {
                await mainSetLocalBoolOption(
                    kOptionAllowMonitorSwitchMinToolbar, false);
              }
              if (mounted) setState(() {});
              reloadAllWindows();
            },
          ),
          if (mainGetLocalBoolOptionSync(kOptionAllowMonitorSwitchMainToolbar))
            KeyedSubtree(
              key: _minToolbarOptionKey,
              child: _OptionCheckBox(
                context,
                'Show on the minimized toolbar',
                kOptionAllowMonitorSwitchMinToolbar,
                isServer: false,
                update: (_) => reloadAllWindows(),
              ),
            ),
        ]));
        break;
      case _GeneralPart.thisComputer:
        if (isWeb) break;
        children.add(_Card(title: 'nd-sec-this-computer-during-sessions', children: [
          if (!outgoingOnly) wallpaper(),
          if (!outgoingOnly)
            _OptionCheckBox(context, 'Adaptive bitrate', kOptionEnableAbr),
          if (isWindows && !outgoingOnly)
            _OptionCheckBox(context, 'Capture screen using DirectX',
                kOptionDirectxCapture),
          hwcodec(),
          audio(context),
          const WaylandCard(),
        ]));
        break;
      case _GeneralPart.network:
        if (isWeb || incomingOnly) break;
        children.add(_Card(title: 'nd-sec-network', children: [
          _OptionCheckBox(context, 'Enable UDP hole punching',
              kOptionEnableUdpPunch,
              isServer: false),
          _OptionCheckBox(context, 'Enable IPv6 P2P connection',
              kOptionEnableIpv6Punch,
              isServer: false),
          _OptionCheckBox(context, 'Sync clipboard between sessions',
              kOptionAllowSyncClipboardBetweenSessions,
              isServer: false),
        ]));
        break;
      case _GeneralPart.drawing:
        if (isWeb || incomingOnly) break;
        children.add(_Card(title: 'nd-sec-drawing', children: [
          if (isLinux)
            _OptionCheckBox(context, 'Always use software rendering',
                kOptionAllowAlwaysSoftwareRender),
          _OptionCheckBox(
            context,
            'Use texture rendering',
            kOptionTextureRender,
            optGetter: bind.mainGetUseTextureRender,
            optSetter: (k, v) async =>
                await bind.mainSetLocalOption(key: k, value: v ? 'Y' : 'N'),
          ),
          if (isWindows)
            _OptionCheckBox(context, 'Use D3D rendering', kOptionD3DRender,
                isServer: false),
        ]));
        break;
    }
    return Column(
        crossAxisAlignment: CrossAxisAlignment.stretch, children: children);
  }

  Widget theme() {
    final current = MyTheme.getThemeModePreference().toShortString();
    onChanged(String value) async {
      await MyTheme.changeDarkMode(MyTheme.themeModeFromString(value));
      setState(() {});
    }

    final isOptFixed = isOptionFixed(kCommConfKeyTheme);
    return SettingsRow(
      label: tr('nd-set-appearance'),
      description: translateOrNull('nd-desc:Theme'),
      control: NdSegmented<String>(
        segments: [
          NdSegment('light', tr('nd-set-light')),
          NdSegment('dark', tr('nd-set-dark')),
          NdSegment('system', tr('nd-set-system')),
        ],
        value: current,
        onChanged: isOptFixed ? null : onChanged,
      ),
    );
  }

  Widget wallpaper() {
    if (bind.isOutgoingOnly()) {
      return const Offstage();
    }

    return futureBuilder(future: () async {
      final support = await bind.mainSupportRemoveWallpaper();
      return support;
    }(), hasData: (data) {
      if (data is bool && data == true) {
        bool value = mainGetBoolOptionSync(kOptionAllowRemoveWallpaper);
        return _OptionCheckBox(
          context,
          'Remove wallpaper during incoming sessions',
          kOptionAllowRemoveWallpaper,
          update: (bool v) {
            setState(() {});
          },
          extra: value
              ? _CountDownButton(
                  text: 'Test',
                  second: 5,
                  onPressed: () {
                    bind.mainTestWallpaper(second: 5);
                  },
                )
              : null,
        );
      }

      return Offstage();
    });
  }

  Widget hwcodec() {
    final hwcodec = bind.mainHasHwcodec();
    final vram = bind.mainHasVram();
    return Offstage(
      offstage: !(hwcodec || vram),
      child: _OptionCheckBox(
        context,
        'Enable hardware codec',
        kOptionEnableHwcodec,
        update: (bool v) {
          if (v) {
            bind.mainCheckHwcodec();
          }
        },
      ),
    );
  }

  Widget audio(BuildContext context) {
    if (bind.isOutgoingOnly()) {
      return const Offstage();
    }

    builder(devices, currentDevice, setDevice) {
      return SettingsRow(
        label: translate('Audio Input Device'),
        description: translateOrNull('nd-desc:Audio Input Device'),
        control: NdSelect<String>(
          width: 240,
          options: [
            for (final d in devices) NdOption<String>(d as String, d),
          ],
          value: currentDevice,
          onChanged: (key) async {
            setDevice(key);
            setState(() {});
          },
        ),
      );
    }

    return AudioInput(builder: builder, isCm: false, isVoiceCall: false);
  }

  bool _recordingLocked = !isWeb && bind.mainIsInstalled();

  /// Changing it on an installed app needs the rights of Unlock, which are
  /// asked for with the first change.
  Future<void> _setRecordIncoming(String key, bool value) async {
    if (!_recordingLocked) return mainSetBoolOption(key, value);
    await unlockSettings(() async {
      _recordingLocked = false;
      await mainSetBoolOption(key, value);
      if (mounted) setState(() {});
    });
  }

  Widget record(BuildContext context) {
    final showRootDir = isWindows && bind.mainIsInstalled();
    return futureBuilder(future: () async {
      String user_dir = bind.mainVideoSaveDirectory(root: false);
      String root_dir =
          showRootDir ? bind.mainVideoSaveDirectory(root: true) : '';
      bool user_dir_exists = await Directory(user_dir).exists();
      bool root_dir_exists =
          showRootDir ? await Directory(root_dir).exists() : false;
      return {
        'user_dir': user_dir,
        'root_dir': root_dir,
        'user_dir_exists': user_dir_exists,
        'root_dir_exists': root_dir_exists,
      };
    }(), hasData: (data) {
      Map<String, dynamic> map = data as Map<String, dynamic>;
      String user_dir = map['user_dir']!;
      String root_dir = map['root_dir']!;
      bool root_dir_exists = map['root_dir_exists']!;
      bool user_dir_exists = map['user_dir_exists']!;
      Widget folder(String labelKey, String dir, bool exists,
          {bool change = false}) {
        return SettingsRow(
          label: tr(labelKey),
          below: GestureDetector(
            onTap: exists ? () => launchUrl(Uri.file(dir)) : null,
            child: Text(dir,
                style: context.ndText.mono.copyWith(
                    fontSize: 13,
                    decoration: exists ? TextDecoration.underline : null)),
          ),
          control: change
              ? NdButton(
                  label: translate('Change'),
                  size: NdButtonSize.sm,
                  onPressed: isOptionFixed(kOptionVideoSaveDirectory)
                      ? null
                      : () async {
                          String? initialDirectory;
                          if (await Directory.fromUri(Uri.directory(user_dir))
                              .exists()) {
                            initialDirectory = user_dir;
                          }
                          String? selectedDirectory = await FilePicker.platform
                              .getDirectoryPath(
                                  initialDirectory: initialDirectory);
                          if (selectedDirectory != null) {
                            await bind.mainSetLocalOption(
                                key: kOptionVideoSaveDirectory,
                                value: selectedDirectory);
                            setState(() {});
                          }
                        })
              : null,
        );
      }

      return _Card(title: 'nd-sec-recording', children: [
        if (!bind.isIncomingOnly())
          _OptionCheckBox(context, 'Automatically record outgoing sessions',
              kOptionAllowAutoRecordOutgoing,
              isServer: false),
        if (!bind.isOutgoingOnly())
          _OptionCheckBox(context, 'Automatically record incoming sessions',
              kOptionAllowAutoRecordIncoming,
              optSetter: _setRecordIncoming),
        if (showRootDir && !bind.isOutgoingOnly())
          folder('nd-set-recordings-incoming', root_dir, root_dir_exists),
        if (!(showRootDir && bind.isIncomingOnly()))
          folder('nd-set-recordings-folder', user_dir, user_dir_exists,
              change: true),
      ]);
    });
  }

  Widget language() {
    return futureBuilder(future: () async {
      String langs = await bind.mainGetLangs();
      return {'langs': langs};
    }(), hasData: (res) {
      Map<String, String> data = res as Map<String, String>;
      List<dynamic> langsList = jsonDecode(data['langs']!);
      Map<String, String> langsMap = {for (var v in langsList) v[0]: v[1]};
      List<String> keys = langsMap.keys.toList();
      List<String> values = langsMap.values.toList();
      keys.insert(0, defaultOptionLang);
      values.insert(0, systemLanguageLabel(localeName, langsMap));
      String currentKey = bind.mainGetLocalOption(key: kCommConfKeyLang);
      if (!keys.contains(currentKey)) {
        currentKey = defaultOptionLang;
      }
      final isOptFixed = isOptionFixed(kCommConfKeyLang);
      return NdSelect<String>(
        width: 240,
        options: [
          for (var i = 0; i < keys.length; i++)
            NdOption(keys[i], values[i], prefix: NdLangFlag(keys[i])),
        ],
        value: currentKey,
        onChanged: isOptFixed
            ? null
            : (key) async {
                await bind.mainSetLocalOption(key: kCommConfKeyLang, value: key);
                if (isWeb) reloadCurrentWindow();
                if (!isWeb) reloadAllWindows();
                if (!isWeb) bind.mainChangeLanguage(lang: key);
              },
      );
    });
  }
}

enum _AccessMode {
  custom,
  full,
  view,
}

class _Safety extends StatefulWidget {
  const _Safety({Key? key}) : super(key: key);

  @override
  State<_Safety> createState() => _SafetyState();
}

class _SafetyState extends State<_Safety> with AutomaticKeepAliveClientMixin {
  @override
  bool get wantKeepAlive => true;
  bool locked = bind.mainIsInstalled();
  final scrollController = ScrollController();

  @override
  Widget build(BuildContext context) {
    super.build(context);
    return Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            _lock(locked, 'Unlock Security Settings', () {
              locked = false;
              setState(() => {});
            }),
            preventMouseKeyBuilder(
              block: locked,
              child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                if (!isWeb && !bind.isOutgoingOnly()) _serviceCard(),
                permissions(context),
                password(context),
                _Card(title: '2FA', children: [tfa()]),
                if (!isChangeIdDisabled())
                  _Card(title: 'ID', children: [changeId()]),
                more(context),
              ]),
            ),
          ],
        );
  }

  final RxBool _serviceStop =
      isWeb ? RxBool(false) : Get.find<RxBool>(tag: 'stop-service');

  /// Allow connections to this computer: today's Service Start / Stop.
  Widget _serviceCard() {
    final hideStopService =
        bind.mainGetBuildinOption(key: kOptionHideStopService) == 'Y';
    return Obx(() {
      if (hideStopService && !_serviceStop.value) return const Offstage();
      return _Card(title: 'nd-sec-connections-to-this-computer', children: [
        AllowConnectionsRow(
          label: tr('nd-set-allow-connections'),
          description: translateOrNull('nd-desc:nd-set-allow-connections'),
          on: !_serviceStop.value,
          locked: locked,
          onChanged: (v) async {
            await start_service(v);
          },
        ),
      ]);
    });
  }

  /// A row with a switch for something the option [key] does not hold
  /// directly (2FA, the Telegram bot, RDP sharing).
  Widget _switchRow(String label, bool value, ValueChanged<bool>? onChanged,
          {String? description}) =>
      SettingsRow(
        label: translate(label),
        description: description ?? translateOrNull('nd-desc:$label'),
        control: NdSwitch(value: value, onChanged: onChanged),
      );

  /// A row whose control opens a dialog: the allowed IPs and IDs, the
  /// unlock PIN, the permanent password.
  Widget _buttonRow(String label, String button, VoidCallback? onPressed,
          {String? description, Widget? leading}) =>
      SettingsRow(
        label: translate(label),
        description: description ?? translateOrNull('nd-desc:$label'),
        control: Row(mainAxisSize: MainAxisSize.min, children: [
          if (leading != null) ...[leading, const SizedBox(width: 12)],
          NdButton(
              label: translate(button),
              size: NdButtonSize.sm,
              onPressed: onPressed),
        ]),
      );

  Widget tfa() {
    final enabled = !locked;
    final has2fa = bind.mainHasValid2FaSync();
    update() async {
      if (mounted) setState(() {});
    }

    onChanged(bool on) {
      if (!on) {
        CommonConfirmDialog(
            gFFI.dialogManager, translate('cancel-2fa-confirm-tip'), () {
          change2fa(callback: update);
        });
      } else {
        change2fa(callback: update);
      }
    }

    final tfa = _switchRow(
        'enable-2fa-title', has2fa, enabled ? onChanged : null,
        description: translateOrNull('nd-desc:nd-set-row-two-step-sign-in'));
    if (!has2fa) {
      return tfa;
    }

    onChangedBot(bool on) {
      if (!on) {
        CommonConfirmDialog(
            gFFI.dialogManager, translate('cancel-bot-confirm-tip'), () {
          changeBot(callback: update);
        });
      } else {
        changeBot(callback: update);
      }
    }

    final bot = Tooltip(
      waitDuration: const Duration(milliseconds: 300),
      message: translate('enable-bot-tip'),
      child: _switchRow('Telegram bot', bind.mainHasValidBotSync(),
          enabled ? onChangedBot : null),
    );

    final trust = Tooltip(
      waitDuration: const Duration(milliseconds: 300),
      message: translate('enable-trusted-devices-tip'),
      child: _OptionCheckBox(
          context, 'Enable trusted devices', kOptionEnableTrustedDevices,
          enabled: enabled,
          update: (_) => setState(() {}),
          extra: mainGetBoolOptionSync(kOptionEnableTrustedDevices)
              ? NdButton(
                  label: translate('Manage trusted devices'),
                  size: NdButtonSize.sm,
                  onPressed: enabled ? manageTrustedDeviceDialog : null)
              : null),
    );

    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [tfa, bot, trust],
    );
  }

  Widget changeId() {
    return ChangeNotifierProvider.value(
        value: gFFI.serverModel,
        child: Consumer<ServerModel>(builder: ((context, model, child) {
          return SettingsRow(
            label: formatGroupedId(model.serverId.text),
            control: NdButton(
                label: translate('Change ID'),
                size: NdButtonSize.sm,
                onPressed: !locked && model.connectStatus > 0
                    ? changeIdDialog
                    : null),
          );
        })));
  }

  Widget permissions(context) {
    bool enabled = !locked;
    String accessMode = bind.mainGetOptionSync(key: kOptionAccessMode);
    _AccessMode mode;
    if (accessMode == 'full') {
      mode = _AccessMode.full;
    } else if (accessMode == 'view') {
      mode = _AccessMode.view;
    } else {
      mode = _AccessMode.custom;
    }
    String currentKey;
    bool? fakeValue;
    switch (mode) {
      case _AccessMode.custom:
        currentKey = defaultOptionAccessMode;
        fakeValue = null;
        break;
      case _AccessMode.full:
        currentKey = 'full';
        fakeValue = true;
        break;
      case _AccessMode.view:
        currentKey = 'view';
        fakeValue = false;
        break;
    }

    return _Card(title: 'Permissions', children: [
      SettingsRow(
        label: tr('nd-set-row-access'),
        description: translateOrNull('nd-desc:nd-set-row-access'),
        control: NdSelect<String>(
          options: [
            NdOption(defaultOptionAccessMode, translate('Custom')),
            NdOption('full', translate('Full Access')),
            NdOption('view', translate('Screen Share')),
          ],
          value: currentKey,
          onChanged: enabled && !isOptionFixed(kOptionAccessMode)
              ? (mode) async {
                  await bind.mainSetOption(key: kOptionAccessMode, value: mode);
                  setState(() {});
                }
              : null,
        ),
      ),
      _OptionCheckBox(context, 'Enable keyboard/mouse', kOptionEnableKeyboard,
          enabled: enabled, fakeValue: fakeValue),
      if (isWindows)
        _OptionCheckBox(
            context, 'Enable remote printer', kOptionEnableRemotePrinter,
            enabled: enabled, fakeValue: fakeValue),
      _OptionCheckBox(context, 'Enable clipboard', kOptionEnableClipboard,
          enabled: enabled, fakeValue: fakeValue),
      _OptionCheckBox(context, 'Enable file transfer', kOptionEnableFileTransfer,
          enabled: enabled, fakeValue: fakeValue),
      _OptionCheckBox(context, 'Enable audio', kOptionEnableAudio,
          enabled: enabled, fakeValue: fakeValue),
      _OptionCheckBox(context, 'Enable camera', kOptionEnableCamera,
          enabled: enabled, fakeValue: fakeValue),
      _OptionCheckBox(context, 'Enable terminal', kOptionEnableTerminal,
          enabled: enabled, fakeValue: fakeValue),
      _OptionCheckBox(context, 'Enable TCP tunneling', kOptionEnableTunnel,
          enabled: enabled, fakeValue: fakeValue),
      _OptionCheckBox(
          context, 'Enable remote restart', kOptionEnableRemoteRestart,
          enabled: enabled, fakeValue: fakeValue),
      _OptionCheckBox(
          context, 'Enable recording session', kOptionEnableRecordSession,
          enabled: enabled, fakeValue: fakeValue),
      // Off by default for callers nobody vouches for on a computer
      // no server manages; ticking the box keeps it on for them too
      // (src/onboard/scam_guard.rs)
      if (isWindows)
        _OptionCheckBox(
            context, 'Enable blocking user input', kOptionEnableBlockInput,
            enabled: enabled,
            fakeValue: fakeValue,
            optGetter: () => _hidingShownOn(kOptionEnableBlockInput),
            optSetter: _setHiding),
      if (bind.mainSupportedPrivacyModeImpls() != '[]')
        _OptionCheckBox(
            context, 'Enable privacy mode', kOptionEnablePrivacyMode,
            enabled: enabled,
            fakeValue: fakeValue,
            optGetter: () => _hidingShownOn(kOptionEnablePrivacyMode),
            optSetter: _setHiding),
      if (!isWeb) privacyModeMethod(enabled),
      _OptionCheckBox(context, 'Enable remote configuration modification',
          kOptionAllowRemoteConfigModification,
          enabled: enabled, fakeValue: fakeValue),
      // Off until the person or the server's strategy turns them on
      _OptionCheckBox(
          context,
          'nd-set-row-share-app-activity-with-the-server',
          kOptionShareAppActivity,
          enabled: enabled,
          fakeValue: fakeValue,
          describeManaged: true,
          optGetter: () => appActivityShownOn(
              bind.mainGetOptionSync(key: kOptionShareAppActivity)),
          optSetter: (key, on) =>
              bind.mainSetOption(key: key, value: appActivityValue(on))),
      _OptionCheckBox(
          context,
          'nd-set-row-share-idle-time-with-the-server',
          kOptionShareIdleTime,
          enabled: enabled,
          fakeValue: fakeValue,
          describeManaged: true,
          note: () => idleTimeEndedByMove(
                  on: bind.mainGetOptionSync(key: kOptionShareIdleTime),
                  server: bind.mainGetOptionSync(key: kOptionIdleTimeServer))
              ? translate('nd-set-idle-moved')
              : null,
          optGetter: () => appActivityShownOn(
              bind.mainGetOptionSync(key: kOptionShareIdleTime)),
          optSetter: (key, on) =>
              bind.mainSetOption(key: key, value: appActivityValue(on))),
    ]);
  }

  /// How this computer blacks out its screen when someone connected to it
  /// asks for privacy mode, beside "Black out your screen". Only where the
  /// computer has more than one way.
  Widget privacyModeMethod(bool enabled) {
    late final List<dynamic> impls;
    try {
      impls = jsonDecode(bind.mainSupportedPrivacyModeImpls());
    } catch (e) {
      debugPrint('failed to parse supported privacy mode impls, err=$e');
      return Offstage();
    }
    if (impls.length < 2) return Offstage();

    const key = 'privacy-mode-impl-key';
    var current = bind.mainGetOptionSync(key: key);
    if (current.isEmpty) current = bind.mainDefaultPrivacyModeImpl();
    const label = 'nd-set-row-privacy-mode-method';
    return SettingsRow(
      label: translate(label),
      description: translateOrNull('nd-desc:$label'),
      enabled: enabled,
      control: NdSelect<String>(
        width: 240,
        options: [
          for (final impl in impls)
            NdOption((impl as List<dynamic>)[0] as String,
                translate(impl[1] as String)),
        ],
        value: current,
        onChanged: enabled && !isOptionFixed(key)
            ? (value) async {
                await bind.mainSetOption(key: key, value: value);
                setState(() {});
              }
            : null,
      ),
    );
  }

  Widget password(BuildContext context) {
    return ChangeNotifierProvider.value(
        value: gFFI.serverModel,
        child: Consumer<ServerModel>(builder: ((context, model, child) {
          bool tmpEnabled = model.verificationMethod != kUsePermanentPassword;
          bool permEnabled = model.verificationMethod != kUseTemporaryPassword;

          onVerificationMethod(String method) async {
            callback() async {
              await model.setVerificationMethod(method);
              await model.updatePasswordModel();
            }

            if (method == kUsePermanentPassword &&
                (await bind.mainGetCommon(key: "permanent-password-set")) !=
                    "true") {
              if (isChangePermanentPasswordDisabled()) {
                await callback();
                return;
              }
              setPasswordDialog(notEmptyCallback: callback);
            } else {
              await callback();
            }
          }

          final modeKeys = <String>[
            'password',
            'click',
            defaultOptionApproveMode
          ];
          var modeInitialKey = model.approveMode;
          if (!modeKeys.contains(modeInitialKey)) {
            modeInitialKey = defaultOptionApproveMode;
          }
          final usePassword = model.approveMode != 'click';

          final isApproveModeFixed = isOptionFixed(kOptionApproveMode);
          final isOptFixedNumOTP =
              isOptionFixed(kOptionAllowNumericOneTimePassword);
          final permanentSet = bind.mainGetCommonSync(
                  key: "permanent-password-set") ==
              "true";
          final orgLine =
              orgApprovalLine(bind.mainGetOptionSync(key: kOptionNdOrgApproval));
          final unattendedLine = unattendedOffLine(
              bind.mainGetOptionSync(key: kOptionNdUnattendedAccess));
          final endedPasswordLine = consolePasswordEndedLine(
              bind.mainGetOptionSync(key: kOptionNdConsolePassword),
              permanentSet: permanentSet);
          return _Card(title: 'Password', children: [
            if (unattendedLine != null)
              Text(unattendedLine,
                      key: const ValueKey('nd-unattended-off-line'),
                      style: context.ndText.body
                          .copyWith(color: context.nd.textMuted))
                  .marginOnly(bottom: 8),
            if (endedPasswordLine != null)
              Text(endedPasswordLine,
                      key: const ValueKey('nd-console-password-ended-line'),
                      style: context.ndText.body
                          .copyWith(color: context.nd.textMuted))
                  .marginOnly(bottom: 8),
            if (orgLine != null)
              Text(orgLine,
                      key: const ValueKey('nd-org-approval-line'),
                      style: context.ndText.body
                          .copyWith(color: context.nd.textMuted))
                  .marginOnly(bottom: 8),
            SettingsRow(
              label: tr('nd-set-row-how-someone-gets-in'),
              description:
                  translateOrNull('nd-desc:nd-set-row-how-someone-gets-in'),
              control: NdSelect<String>(
                width: 260,
                options: [
                  NdOption(modeKeys[0],
                      translate('Accept sessions via password')),
                  NdOption(
                      modeKeys[1], translate('Accept sessions via click')),
                  NdOption(modeKeys[2], translate('Accept sessions via both')),
                ],
                value: modeInitialKey,
                onChanged: !locked && !isApproveModeFixed
                    ? (key) => model.setApproveMode(key)
                    : null,
              ),
            ),
            if (usePassword)
              SettingsRow(
                label: tr('nd-set-row-which-password-works'),
                description:
                    translateOrNull('nd-desc:nd-set-row-which-password-works'),
                control: NdSelect<String>(
                  width: 260,
                  options: [
                    NdOption(kUseTemporaryPassword,
                        translate('Use one-time password')),
                    NdOption(kUsePermanentPassword,
                        translate('Use permanent password')),
                    NdOption(
                        kUseBothPasswords, translate('Use both passwords')),
                  ],
                  value: model.verificationMethod,
                  onChanged: locked ? null : onVerificationMethod,
                ),
              ),
            if (usePassword)
              SettingsRow(
                label: translate('One-time password length'),
                description:
                    translateOrNull('nd-desc:One-time password length'),
                enabled: tmpEnabled,
                control: NdSegmented<String>(
                  segments: const [
                    NdSegment('6', '6'),
                    NdSegment('8', '8'),
                    NdSegment('10', '10'),
                  ],
                  value: model.temporaryPasswordLength,
                  onChanged: tmpEnabled && !locked
                      ? (value) async {
                          await model.setTemporaryPasswordLength(value);
                          await model.updatePasswordModel();
                        }
                      : null,
                ),
              ),
            if (usePassword)
              SettingsRow(
                label: translate('Numeric one-time password'),
                description:
                    translateOrNull('nd-desc:Numeric one-time password'),
                enabled: tmpEnabled,
                control: NdSwitch(
                  value: model.allowNumericOneTimePassword,
                  onChanged: !isOptFixedNumOTP && tmpEnabled && !locked
                      ? (_) => model.switchAllowNumericOneTimePassword()
                      : null,
                ),
              ),
            if (usePassword && !isChangePermanentPasswordDisabled())
              SettingsRow(
                label: translate('Set permanent password'),
                description: permanentSet
                    ? translate('password-hidden-tip')
                    : translateOrNull('nd-desc:Set permanent password'),
                enabled: permEnabled,
                control: NdButton(
                  label: translate('Set Password'),
                  size: NdButtonSize.sm,
                  onPressed: permEnabled && !locked
                      ? () => setPasswordDialog(
                          notEmptyCallback: () => setState(() {}))
                      : null,
                ),
              ),
          ]);
        })));
  }

  Widget more(BuildContext context) {
    bool enabled = !locked;
    return _Card(title: 'Security', children: [
      if (isWindows && bind.mainIsInstalled()) shareRdp(context, enabled),
      _OptionCheckBox(context, 'Deny LAN discovery', 'enable-lan-discovery',
          reverse: true, enabled: enabled),
      ...directIp(context),
      whitelist(),
      ipBlocklist(),
      idWhitelist(),
      ...autoDisconnect(context),
      _OptionCheckBox(context, 'keep-awake-during-incoming-sessions-label',
          kOptionKeepAwakeDuringIncomingSessions,
          reverse: false, enabled: enabled),
      if (bind.mainIsInstalled())
        _OptionCheckBox(context, 'allow-only-conn-window-open-tip',
            'allow-only-conn-window-open',
            reverse: false, enabled: enabled),
      if (bind.mainIsInstalled() && !isUnlockPinDisabled()) unlockPin()
    ]);
  }

  Widget shareRdp(BuildContext context, bool enabled) {
    return _switchRow('Enable RDP session sharing', bind.mainIsShareRdp(),
        enabled
            ? (on) async {
                await bind.mainSetShareRdp(enable: on);
                setState(() {});
              }
            : null);
  }

  /// The number under a switch (the direct access port, the inactivity
  /// timeout), with Apply.
  Widget _numberRow(String label, String key, String placeholder) {
    final isOptFixed = isOptionFixed(key);
    return SettingsRow(
      label: translate(label),
      control: SettingsApplyField(
        value: bind.mainGetOptionSync(key: key),
        placeholder: placeholder,
        semanticLabel: translate(label),
        enabled: !locked && !isOptFixed,
        inputFormatters: [
          FilteringTextInputFormatter.allow(RegExp(
              r'^([0-9]|[1-9]\d|[1-9]\d{2}|[1-9]\d{3}|[1-5]\d{4}|6[0-4]\d{3}|65[0-4]\d{2}|655[0-2]\d|6553[0-5])$')),
        ],
        onApply: (text) => bind.mainSetOption(key: key, value: text),
      ),
    );
  }

  List<Widget> directIp(BuildContext context) {
    update(bool v) => setState(() {});
    final on = option2bool(
        kOptionDirectServer, bind.mainGetOptionSync(key: kOptionDirectServer));
    return [
      _OptionCheckBox(context, 'Enable direct IP access', kOptionDirectServer,
          update: update, enabled: !locked),
      if (on) _numberRow('Port', kOptionDirectAccessPort, '21118'),
    ];
  }

  /// The allowed or blocked IPs, or the allowed IDs: Change opens the list,
  /// the warning mark says that one is set.
  Widget _allowList(String label, String tip, String key, bool Function() set,
      void Function({Function()? callback}) change) {
    return Tooltip(
      message: translate(tip),
      child: _buttonRow(
        label,
        'Change',
        !locked && !isOptionFixed(key)
            ? () => change(callback: () async {
                  if (mounted) setState(() {});
                })
            : null,
        leading: set()
            ? Icon(NdIcons.warning, size: 18, color: context.nd.warning)
            : null,
      ),
    );
  }

  Widget whitelist() => _allowList(
      'Use IP Whitelisting',
      'whitelist_tip',
      kOptionWhitelist,
      () => ipListNotEmpty(kOptionWhitelist),
      ({callback}) => changeIpList(kOptionWhitelist, callback: callback));

  Widget ipBlocklist() => _allowList(
      'nd-blocked-ips',
      'nd-desc:nd-blocked-ips',
      kOptionIpBlocklist,
      () => ipListNotEmpty(kOptionIpBlocklist),
      ({callback}) => changeIpList(kOptionIpBlocklist, callback: callback));

  Widget idWhitelist() => _allowList('Use ID whitelisting', 'id_whitelist_tip',
      kOptionIdWhitelist, idWhitelistNotEmpty, changeIdWhiteList);

  List<Widget> autoDisconnect(BuildContext context) {
    update(bool v) => setState(() {});
    final on = option2bool(kOptionAllowAutoDisconnect,
        bind.mainGetOptionSync(key: kOptionAllowAutoDisconnect));
    return [
      _OptionCheckBox(
          context, 'auto_disconnect_option_tip', kOptionAllowAutoDisconnect,
          update: update, enabled: !locked),
      if (on)
        _numberRow('Timeout in minutes', kOptionAutoDisconnectTimeout, '10'),
    ];
  }

  Widget unlockPin() {
    return UnlockPinRow(
      pinSet: bind.mainIsUnlockPinSet(),
      enabled: !locked,
      onChanged: () => changeUnlockPinDialog(() {
        if (mounted) setState(() {});
      }),
    );
  }
}

/// Unlock with PIN on Security: Set PIN, or Change once a PIN is set. It
/// depends on the page's lock only: the PIN is no option a custom build
/// fixes (a build turns it off with disable-unlock-pin, which hides the
/// row).
class UnlockPinRow extends StatelessWidget {
  final bool pinSet;
  final bool enabled;
  final VoidCallback onChanged;

  const UnlockPinRow(
      {Key? key,
      required this.pinSet,
      required this.enabled,
      required this.onChanged})
      : super(key: key);

  @override
  Widget build(BuildContext context) {
    return SettingsRow(
      label: translate('Unlock with PIN'),
      description: translateOrNull('nd-desc:Unlock with PIN'),
      control: NdButton(
        label: translate(pinSet ? 'Change' : 'Set PIN'),
        size: NdButtonSize.sm,
        onPressed: enabled ? onChanged : null,
      ),
    );
  }
}

class _Network extends StatefulWidget {
  const _Network({Key? key}) : super(key: key);

  @override
  State<_Network> createState() => _NetworkState();
}

class _NetworkState extends State<_Network> with AutomaticKeepAliveClientMixin {
  @override
  bool get wantKeepAlive => true;
  bool locked = !isWeb && bind.mainIsInstalled();

  final scrollController = ScrollController();

  @override
  Widget build(BuildContext context) {
    super.build(context);
    return Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
      _lock(locked, 'Unlock Network Settings', () {
        locked = false;
        setState(() => {});
      }),
      serverSummary(),
      preventMouseKeyBuilder(
        block: locked,
        child: Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
          network(context),
        ]),
      ),
    ]);
  }

  /// Status, addresses and key, with Join a server and Set up by hand.
  Widget serverSummary() {
    final hideServer =
        bind.mainGetBuildinOption(key: kOptionHideServerSetting) == 'Y';
    // Read again once a server is set up by hand, also from the first start,
    // or joined from here.
    return Obx(() => _serverSummary(hideServer, serverSettingsSaved.value));
  }

  /// The server options and the connect status, read as Home reads them.
  static Future<ServerReading> _readServer() async {
    Map<String, dynamic> options = {};
    try {
      options = jsonDecode(await bind.mainGetOptions()) as Map<String, dynamic>;
    } catch (_) {}
    var connected = false;
    try {
      final status =
          jsonDecode(await bind.mainGetConnectStatus()) as Map<String, dynamic>;
      connected = connectedOf(status);
    } catch (_) {}
    final waits = await bind.mainGetCommon(key: 'nd-server-offer') == 'true';
    return ServerReading(
        options: options,
        connected: connected,
        waits: waits,
        allowCommand: waits && isLinux
            ? await bind.mainGetCommon(key: 'nd-server-allow-command')
            : '');
  }

  Widget _serverSummary(bool hideServer, int saved) {
    return LiveServerReading(
      // Read at once again after a hand setup.
      key: ValueKey('server-summary-$saved'),
      read: _readServer,
      builder: (context, reading) {
        final options = reading.options;
        final config = ServerConfig.fromOptions(options);
        return ServerSummary(
              connected: reading.connected,
              server: config.idServer,
              relay: config.relayServer,
              api: config.apiServer,
              keyText: config.key,
              allowCommand: reading.allowCommand,
              staffAsk: options[kOptionNdOrgApproval] == 'waits',
              onAllow: reading.waits && !isLinux
                  ? () => bind.mainGetCommon(key: 'nd-server-allow')
                  : null,
              actions: hideServer
                  ? const []
                  : serverSummaryActions(
                      locked: locked,
                      // What the summary shows: once a join, pairing or hand
                      // setup sets a server, the next reading locks the
                      // buttons.
                      config: config,
                      onJoin: () => showJoinServerDialog(
                          OnboardingService.instance,
                          currentServer: config.idServer,
                          knownConsole:
                              (options['neodesk-console'] ?? '').toString(),
                          consolePassword:
                              options[kOptionNdConsolePassword] == 'active'),
                      onSetUpByHand: () async {
                        await showSetupByHand();
                        if (mounted) setState(() {});
                      },
                      onPair: showPairWithCodeDialog,
                      onCopyKey: () =>
                          Clipboard.setData(ClipboardData(text: config.key)),
                    ),
            );
      },
    );
  }

  Widget network(BuildContext context) {
    final hideServer =
        bind.mainGetBuildinOption(key: kOptionHideServerSetting) == 'Y';
    final hideProxy =
        isWeb || bind.mainGetBuildinOption(key: kOptionHideProxySetting) == 'Y';
    final hideWebSocket = isWeb ||
        bind.mainGetBuildinOption(key: kOptionHideWebSocketSetting) == 'Y';

    if (hideServer && hideProxy && hideWebSocket) {
      return Offstage();
    }

    final outgoingOnly = bind.isOutgoingOnly();
    Widget switchRow(String label, String optionKey,
            {bool Function()? get, Future<void> Function(bool)? set}) =>
        SettingsRow(
          label: translate(label),
          description: translateOrNull('nd-desc:$label'),
          control: NdSwitch(
            value: get != null ? get() : mainGetBoolOptionSync(optionKey),
            onChanged: locked || isOptionFixed(optionKey)
                ? null
                : (value) async {
                    if (set != null) {
                      await set(value);
                    } else {
                      await mainSetBoolOption(optionKey, value);
                    }
                    setState(() {});
                  },
          ),
        );

    return _Card(
      title: 'nd-sec-connection',
      children: [
        if (!hideProxy)
          SettingsRow(
            label: translate('Socks5/Http(s) Proxy'),
            description: translateOrNull('nd-desc:Socks5/Http(s) Proxy'),
            control: NdButton(
                label: tr('nd-set-up'),
                size: NdButtonSize.sm,
                onPressed: locked ? null : changeSocks5Proxy),
          ),
        if (!hideWebSocket) switchRow('Use WebSocket', kOptionAllowWebSocket),
        if (!isWeb)
          futureBuilder(
            future: bind.mainIsUsingPublicServer(),
            hasData: (isUsingPublicServer) {
              if (isUsingPublicServer) return Offstage();
              return Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  if (!outgoingOnly)
                    switchRow('Disable UDP', kOptionDisableUdp,
                        get: () =>
                            bind.mainGetOptionSync(key: kOptionDisableUdp) ==
                            'Y',
                        set: (v) => bind.mainSetOption(
                            key: kOptionDisableUdp, value: v ? 'Y' : 'N')),
                  switchRow('Allow insecure TLS fallback',
                      kOptionAllowInsecureTLSFallback),
                ],
              );
            },
          ),
      ],
    );
  }
}

bool _supportsKeyboardModeDefault(String inputSources) {
  try {
    final sources = jsonDecode(inputSources);
    return sources is List &&
        sources.any((source) =>
            source is List &&
            source.isNotEmpty &&
            source.first == 'Input source 1');
  } on FormatException {
    return false;
  }
}

class DesktopDisplaySettings extends StatefulWidget {
  const DesktopDisplaySettings({Key? key}) : super(key: key);

  @override
  State<DesktopDisplaySettings> createState() => _DisplayState();
}

class _DisplayState extends State<DesktopDisplaySettings> {
  @override
  Widget build(BuildContext context) {
    return _Card(title: 'nd-sec-new-sessions-you-start', children: [
      viewStyle(context),
      scrollStyle(context),
      imageQuality(context),
      codec(context),
      if (isDesktop) trackpadSpeed(context),
      if (isWeb
          ? isWebDesktop
          : _supportsKeyboardModeDefault(bind.mainSupportedInputSource()))
        keyboardMode(),
      other(context),
    ]);
  }

  Widget keyboardMode() {
    final fixed = isOptionFixed(kOptionKeyboardMode);
    return SettingsRow(
      label: translate('Keyboard mode'),
      control: NdSelect<String>(
        options: [
          NdOption(kKeyMapMode, translate('Map mode')),
          NdOption(kKeyTranslateMode, translate('Translate mode')),
          NdOption(kKeyLegacyMode, translate('Legacy mode')),
        ],
        value: bind.mainGetUserDefaultOption(key: kOptionKeyboardMode),
        onChanged: fixed
            ? null
            : (mode) async {
                await bind.mainSetUserDefaultOption(
                    key: kOptionKeyboardMode, value: mode);
                if (mounted) setState(() {});
              },
      ),
    );
  }

  Widget viewStyle(BuildContext context) {
    final isOptFixed = isOptionFixed(kOptionViewStyle);
    onChanged(String value) async {
      await bind.mainSetUserDefaultOption(key: kOptionViewStyle, value: value);
      setState(() {});
    }

    final groupValue = bind.mainGetUserDefaultOption(key: kOptionViewStyle);
    return _Card(title: 'Default View Style', children: [
      _Radio(context,
          value: kRemoteViewStyleOriginal,
          groupValue: groupValue,
          label: 'Scale original',
          onChanged: isOptFixed ? null : onChanged),
      _Radio(context,
          value: kRemoteViewStyleAdaptive,
          groupValue: groupValue,
          label: 'Scale adaptive',
          onChanged: isOptFixed ? null : onChanged),
    ]);
  }

  Widget scrollStyle(BuildContext context) {
    final isOptFixed = isOptionFixed(kOptionScrollStyle);
    onChanged(String value) async {
      await bind.mainSetUserDefaultOption(
          key: kOptionScrollStyle, value: value);
      setState(() {});
    }

    final groupValue = bind.mainGetUserDefaultOption(key: kOptionScrollStyle);

    onEdgeScrollEdgeThicknessChanged(double value) async {
      await bind.mainSetUserDefaultOption(
          key: kOptionEdgeScrollEdgeThickness, value: value.round().toString());
      setState(() {});
    }

    return _Card(title: 'Default Scroll Style', children: [
      _Radio(context,
          value: kRemoteScrollStyleAuto,
          groupValue: groupValue,
          label: 'ScrollAuto',
          onChanged: isOptFixed ? null : onChanged),
      _Radio(context,
          value: kRemoteScrollStyleBar,
          groupValue: groupValue,
          label: 'Scrollbar',
          onChanged: isOptFixed ? null : onChanged),
      if (!isWeb) ...[
        _Radio(context,
            value: kRemoteScrollStyleEdge,
            groupValue: groupValue,
            label: 'ScrollEdge',
            onChanged: isOptFixed ? null : onChanged),
        Offstage(
            offstage: groupValue != kRemoteScrollStyleEdge,
            child: EdgeThicknessControl(
              value: double.tryParse(bind.mainGetUserDefaultOption(
                      key: kOptionEdgeScrollEdgeThickness)) ??
                  100.0,
              onChanged: isOptionFixed(kOptionEdgeScrollEdgeThickness)
                  ? null
                  : onEdgeScrollEdgeThicknessChanged,
            )),
      ],
    ]);
  }

  Widget imageQuality(BuildContext context) {
    onChanged(String value) async {
      await bind.mainSetUserDefaultOption(
          key: kOptionImageQuality, value: value);
      setState(() {});
    }

    final isOptFixed = isOptionFixed(kOptionImageQuality);
    final groupValue = bind.mainGetUserDefaultOption(key: kOptionImageQuality);
    return _Card(title: 'Default Image Quality', children: [
      _Radio(context,
          value: kRemoteImageQualityBest,
          groupValue: groupValue,
          label: 'Good image quality',
          onChanged: isOptFixed ? null : onChanged),
      _Radio(context,
          value: kRemoteImageQualityBalanced,
          groupValue: groupValue,
          label: 'Balanced',
          onChanged: isOptFixed ? null : onChanged),
      _Radio(context,
          value: kRemoteImageQualityLow,
          groupValue: groupValue,
          label: 'Optimize reaction time',
          onChanged: isOptFixed ? null : onChanged),
      _Radio(context,
          value: kRemoteImageQualityCustom,
          groupValue: groupValue,
          label: 'Custom',
          onChanged: isOptFixed ? null : onChanged),
      Offstage(
        offstage: groupValue != kRemoteImageQualityCustom,
        child: customImageQualitySetting(),
      )
    ]);
  }

  Widget trackpadSpeed(BuildContext context) {
    final initSpeed =
        (int.tryParse(bind.mainGetUserDefaultOption(key: kKeyTrackpadSpeed)) ??
            kDefaultTrackpadSpeed);
    final curSpeed = SimpleWrapper(initSpeed);
    void onDebouncer(int v) {
      bind.mainSetUserDefaultOption(
          key: kKeyTrackpadSpeed, value: v.toString());
      // It's better to notify all sessions that the default speed is changed.
      // But it may also be ok to take effect in the next connection.
    }

    return _Card(title: 'Default trackpad speed', children: [
      TrackpadSpeedWidget(
        value: curSpeed,
        onDebouncer: onDebouncer,
      ),
    ]);
  }

  Widget codec(BuildContext context) {
    onChanged(String value) async {
      await bind.mainSetUserDefaultOption(
          key: kOptionCodecPreference, value: value);
      setState(() {});
    }

    final groupValue =
        bind.mainGetUserDefaultOption(key: kOptionCodecPreference);
    var hwRadios = [];
    final isOptFixed = isOptionFixed(kOptionCodecPreference);
    try {
      final Map codecsJson = jsonDecode(bind.mainSupportedHwdecodings());
      final h264 = codecsJson['h264'] ?? false;
      final h265 = codecsJson['h265'] ?? false;
      if (h264) {
        hwRadios.add(_Radio(context,
            value: 'h264',
            groupValue: groupValue,
            label: 'H264',
            onChanged: isOptFixed ? null : onChanged));
      }
      if (h265) {
        hwRadios.add(_Radio(context,
            value: 'h265',
            groupValue: groupValue,
            label: 'H265',
            onChanged: isOptFixed ? null : onChanged));
      }
    } catch (e) {
      debugPrint("failed to parse supported hwdecodings, err=$e");
    }
    return _Card(title: 'Default Codec', children: [
      _Radio(context,
          value: 'auto',
          groupValue: groupValue,
          label: 'Auto',
          onChanged: isOptFixed ? null : onChanged),
      _Radio(context,
          value: 'vp8',
          groupValue: groupValue,
          label: 'VP8',
          onChanged: isOptFixed ? null : onChanged),
      _Radio(context,
          value: 'vp9',
          groupValue: groupValue,
          label: 'VP9',
          onChanged: isOptFixed ? null : onChanged),
      _Radio(context,
          value: 'av1',
          groupValue: groupValue,
          label: 'AV1',
          onChanged: isOptFixed ? null : onChanged),
      ...hwRadios,
    ]);
  }

  Widget otherRow(String label, String key) {
    final value = bind.mainGetUserDefaultOption(key: key) == 'Y';
    final isOptFixed = isOptionFixed(key);
    onChanged(bool b) async {
      await bind.mainSetUserDefaultOption(
          key: key,
          value: b
              ? 'Y'
              : (key == kOptionEnableFileCopyPaste ? 'N' : defaultOptionNo));
      setState(() {});
    }

    return GestureDetector(
        child: Row(
          children: [
            Checkbox(
                    value: value,
                    onChanged: isOptFixed ? null : (_) => onChanged(!value))
                .marginOnly(right: 5),
            Expanded(
              child: Text(translate(label)),
            )
          ],
        ).marginOnly(left: _kCheckBoxLeftMargin),
        onTap: isOptFixed ? null : () => onChanged(!value));
  }

  Widget other(BuildContext context) {
    final children =
        otherDefaultSettings().map((e) => otherRow(e.$1, e.$2)).toList();
    return _Card(title: 'Other Default Options', children: children);
  }
}

class _Account extends StatefulWidget {
  const _Account({Key? key}) : super(key: key);

  @override
  State<_Account> createState() => _AccountState();
}

class _AccountState extends State<_Account> {
  @override
  Widget build(BuildContext context) {
    return _Card(
        title: 'nd-sec-account', children: [accountAction(), useInfo()]);
  }

  Widget accountAction() {
    return Obx(() => _Button(
        gFFI.userModel.userName.value.isEmpty
            ? 'Login'
            : '${translate('Logout')} (${gFFI.userModel.accountLabelWithHandle})',
        () => {
              gFFI.userModel.userName.value.isEmpty
                  ? loginDialog()
                  : logOutConfirmDialog()
            }));
  }

  Widget useInfo() {
    return Obx(() => Offstage(
          offstage: gFFI.userModel.userName.value.isEmpty,
          child: Container(
            padding: const EdgeInsets.all(12),
            decoration: BoxDecoration(
              color: Theme.of(context).colorScheme.surfaceContainerHighest,
              borderRadius: BorderRadius.circular(10),
            ),
            child: Builder(builder: (context) {
              final avatarWidget = _buildUserAvatar();
              return Row(
                children: [
                  if (avatarWidget != null) avatarWidget,
                  const SizedBox(width: 12),
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          gFFI.userModel.displayNameOrUserName,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(
                            fontSize: 16,
                            fontWeight: FontWeight.w600,
                          ),
                        ),
                        const SizedBox(height: 2),
                        SelectionArea(
                          child: Text(
                            '@${gFFI.userModel.userName.value}',
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: TextStyle(
                              fontSize: 13,
                              color:
                                  Theme.of(context).textTheme.bodySmall?.color,
                            ),
                          ),
                        ),
                      ],
                    ),
                  ),
                ],
              );
            }),
          ),
        )).marginOnly(left: 18, top: 16);
  }

  Widget? _buildUserAvatar() {
    // Resolve relative avatar path at display time
    final avatar =
        bind.mainResolveAvatarUrl(avatar: gFFI.userModel.avatar.value);
    return buildAvatarWidget(
      avatar: avatar,
      size: 44,
    );
  }
}

class _Checkbox extends StatefulWidget {
  final String label;
  final bool Function() getValue;
  final Future<void> Function(bool) setValue;

  const _Checkbox(
      {Key? key,
      required this.label,
      required this.getValue,
      required this.setValue})
      : super(key: key);

  @override
  State<_Checkbox> createState() => _CheckboxState();
}

class _CheckboxState extends State<_Checkbox> {
  var value = false;

  @override
  initState() {
    super.initState();
    value = widget.getValue();
  }

  @override
  Widget build(BuildContext context) {
    onChanged(bool b) async {
      await widget.setValue(b);
      setState(() {
        value = widget.getValue();
      });
    }

    return GestureDetector(
      child: Row(
        children: [
          Checkbox(
            value: value,
            onChanged: (_) => onChanged(!value),
          ).marginOnly(right: 5),
          Expanded(
            child: Text(translate(widget.label)),
          )
        ],
      ).marginOnly(left: _kCheckBoxLeftMargin),
      onTap: () => onChanged(!value),
    );
  }
}

class _Printer extends StatefulWidget {
  const _Printer({super.key});

  @override
  State<_Printer> createState() => __PrinterState();
}

class __PrinterState extends State<_Printer> {
  @override
  Widget build(BuildContext context) {
    return _Card(title: 'nd-sec-printing', children: [
      outgoing(context),
      incoming(context),
    ]);
  }

  Widget outgoing(BuildContext context) {
    Widget tipClientNotInstalled() {
      return Align(
        alignment: Alignment.topLeft,
        child:
            Text(translate('printer-requires-installed-{$appName}-client-tip')),
      ).marginOnly(left: _kCardLeftMargin);
    }

    Widget tipPrinterNotInstalled() {
      final failedMsg = ''.obs;
      platformFFI.registerEventHandler(
          'install-printer-res', 'install-printer-res', (evt) async {
        if (evt['success'] as bool) {
          setState(() {});
        } else {
          failedMsg.value = evt['msg'] as String;
        }
      }, replace: true);
      return Column(children: [
        Obx(
          () => failedMsg.value.isNotEmpty
              ? Offstage()
              : Align(
                  alignment: Alignment.topLeft,
                  child: Text(translate('printer-{$appName}-not-installed-tip'))
                      .marginOnly(bottom: 10.0),
                ),
        ),
        Obx(
          () => failedMsg.value.isEmpty
              ? Offstage()
              : Align(
                  alignment: Alignment.topLeft,
                  child: Text(failedMsg.value,
                          style: DefaultTextStyle.of(context)
                              .style
                              .copyWith(color: context.nd.danger))
                      .marginOnly(bottom: 10.0)),
        ),
        _Button('Install {$appName} Printer', () {
          failedMsg.value = '';
          bind.mainSetCommon(key: 'install-printer', value: '');
        })
      ]).marginOnly(left: _kCardLeftMargin, bottom: 2.0);
    }

    Widget tipReady() {
      return Align(
        alignment: Alignment.topLeft,
        child: Text(translate('printer-{$appName}-ready-tip')),
      ).marginOnly(left: _kCardLeftMargin);
    }

    final installed = bind.mainIsInstalled();
    // `is-printer-installed` may fail, but it's rare case.
    // Add additional error message here if it's really needed.
    final isPrinterInstalled =
        bind.mainGetCommonSync(key: 'is-printer-installed') == 'true';

    return _Card(title: 'Outgoing Print Jobs', children: [
      if (!installed) tipClientNotInstalled(),
      if (installed && !isPrinterInstalled) tipPrinterNotInstalled(),
      if (installed && isPrinterInstalled) tipReady()
    ]);
  }

  Widget incoming(BuildContext context) {
    onRadioChanged(String value) async {
      await bind.mainSetLocalOption(
          key: kKeyPrinterIncomingJobAction, value: value);
      setState(() {});
    }

    PrinterOptions printerOptions = PrinterOptions.load();
    return _Card(title: 'Incoming Print Jobs', children: [
      _Radio(context,
          value: kValuePrinterIncomingJobDismiss,
          groupValue: printerOptions.action,
          label: 'Dismiss',
          onChanged: onRadioChanged),
      _Radio(context,
          value: kValuePrinterIncomingJobDefault,
          groupValue: printerOptions.action,
          label: 'use-the-default-printer-tip',
          onChanged: onRadioChanged),
      _Radio(context,
          value: kValuePrinterIncomingJobSelected,
          groupValue: printerOptions.action,
          label: 'use-the-selected-printer-tip',
          onChanged: onRadioChanged),
      if (printerOptions.printerNames.isNotEmpty)
        ComboBox(
          initialKey: printerOptions.printerName,
          keys: printerOptions.printerNames,
          values: printerOptions.printerNames,
          enabled: printerOptions.action == kValuePrinterIncomingJobSelected,
          onChanged: (value) async {
            await bind.mainSetLocalOption(
                key: kKeyPrinterSelected, value: value);
            setState(() {});
          },
        ).marginOnly(left: 10),
      _OptionCheckBox(
        context,
        'auto-print-tip',
        kKeyPrinterAllowAutoPrint,
        isServer: false,
        enabled: printerOptions.action != kValuePrinterIncomingJobDismiss,
      )
    ]);
  }
}

class _Branding extends StatefulWidget {
  const _Branding({Key? key}) : super(key: key);

  @override
  State<_Branding> createState() => _BrandingState();
}

class _BrandingState extends State<_Branding> {
  late final TextEditingController _companyController;
  late final TextEditingController _phoneController;
  late final TextEditingController _emailController;
  late final TextEditingController _websiteController;
  late final TextEditingController _accentController;
  late final TextEditingController _backgroundController;
  String? _pendingLogoPath;
  bool _removeLogo = false;

  @override
  void initState() {
    super.initState();
    final branding = BrandingModel.current;
    branding.load();
    _companyController =
        TextEditingController(text: branding.companyName.value);
    _phoneController = TextEditingController(text: branding.phone.value);
    _emailController = TextEditingController(text: branding.email.value);
    _websiteController = TextEditingController(text: branding.website.value);
    _accentController = TextEditingController(text: branding.accentColor.value);
    _backgroundController =
        TextEditingController(text: branding.backgroundColor.value);
  }

  @override
  void dispose() {
    _companyController.dispose();
    _phoneController.dispose();
    _emailController.dispose();
    _websiteController.dispose();
    _accentController.dispose();
    _backgroundController.dispose();
    super.dispose();
  }

  Widget _field(String label, String optionKey, TextEditingController controller,
      {String? hint}) {
    final fixed =
        isOptionFixed(optionKey) || BrandingModel.current.isManagedByServer;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(translate(label), style: const TextStyle(fontSize: _kContentFontSize))
            .marginOnly(left: _kContentHMargin, bottom: 4),
        TextField(
          controller: controller,
          enabled: !fixed,
          decoration: InputDecoration(
            isDense: true,
            hintText: hint,
            contentPadding:
                const EdgeInsets.symmetric(horizontal: 10, vertical: 10),
            border: const OutlineInputBorder(),
          ),
        ).marginOnly(left: _kContentHMargin, right: _kContentHMargin, bottom: 10),
      ],
    );
  }

  Widget _colorField(String label, String optionKey,
      TextEditingController controller, Color fallback) {
    final fixed =
        isOptionFixed(optionKey) || BrandingModel.current.isManagedByServer;
    final parsed = BrandingModel.parseHexColor(controller.text);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(translate(label),
                style: const TextStyle(fontSize: _kContentFontSize))
            .marginOnly(left: _kContentHMargin, bottom: 4),
        Row(
          children: [
            Container(
              width: 28,
              height: 28,
              decoration: BoxDecoration(
                color: parsed ?? fallback,
                borderRadius: BorderRadius.circular(6),
                border: Border.all(
                  color: Theme.of(context).dividerColor,
                ),
              ),
            ),
            const SizedBox(width: 8),
            Expanded(
              child: TextField(
                controller: controller,
                enabled: !fixed,
                onChanged: (_) => setState(() {}),
                decoration: const InputDecoration(
                  isDense: true,
                  hintText: '#RRGGBB',
                  contentPadding:
                      EdgeInsets.symmetric(horizontal: 10, vertical: 10),
                  border: OutlineInputBorder(),
                ),
              ),
            ),
          ],
        ).marginOnly(
            left: _kContentHMargin, right: _kContentHMargin, bottom: 10),
      ],
    );
  }

  /// Empty input stays empty. Valid hex becomes `#RRGGBB` or `#AARRGGBB`.
  /// Returns null when the text is not a color.
  String? _normalizeColor(String raw) {
    final trimmed = raw.trim();
    if (trimmed.isEmpty) return '';
    if (BrandingModel.parseHexColor(trimmed) == null) return null;
    var hex = trimmed;
    if (hex.startsWith('#')) hex = hex.substring(1);
    return '#${hex.toUpperCase()}';
  }

  bool get _logoFixed =>
      isOptionFixed(kOptionBrandingLogo) ||
      BrandingModel.current.isManagedByServer;

  Widget _logoSection() {
    final branding = BrandingModel.current;
    return Obx(() {
      final showExisting = !_removeLogo &&
          _pendingLogoPath == null &&
          branding.hasLogo.value &&
          branding.logoPath.value.isNotEmpty;
      final previewPath = _pendingLogoPath ??
          (showExisting ? branding.logoPath.value : null);
      return Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(translate('Company logo'),
                  style: const TextStyle(fontSize: _kContentFontSize))
              .marginOnly(left: _kContentHMargin, bottom: 6),
          if (previewPath != null)
            BrandingLogoImage(
              path: previewPath,
              cacheKey:
                  'branding-preview-$previewPath-${branding.logoEpoch.value}',
              maxWidth: 200,
              maxHeight: 80,
              fit: BoxFit.contain,
            ).marginOnly(left: _kContentHMargin, bottom: 8),
          Row(
            children: [
              ElevatedButton(
                onPressed: _logoFixed
                    ? null
                    : () async {
                        final result = await FilePicker.platform.pickFiles(
                          type: FileType.custom,
                          allowedExtensions: ['png', 'jpg', 'jpeg', 'webp'],
                        );
                        if (result == null || result.files.isEmpty) return;
                        final path = result.files.single.path;
                        if (path == null) return;
                        final file = File(path);
                        if (!await file.exists()) return;
                        final len = await file.length();
                        if (len <= 0 || len > kBrandingLogoMaxBytes) {
                          showToast(translate('Logo too large'));
                          return;
                        }
                        setState(() {
                          _pendingLogoPath = path;
                          _removeLogo = false;
                        });
                      },
                child: Text(translate('Choose logo')),
              ),
              const SizedBox(width: 8),
              ElevatedButton(
                onPressed: _logoFixed ||
                        (previewPath == null && !branding.hasLogo.value)
                    ? null
                    : () {
                        setState(() {
                          _pendingLogoPath = null;
                          _removeLogo = true;
                        });
                      },
                child: Text(translate('Remove logo')),
              ),
            ],
          ).marginOnly(left: _kContentHMargin, bottom: 10),
        ],
      );
    });
  }

  Future<void> _onSave() async {
    final branding = BrandingModel.current;
    final accent = _normalizeColor(_accentController.text);
    final background = _normalizeColor(_backgroundController.text);
    if (accent == null || background == null) {
      showToast(translate('Invalid color'));
      return;
    }
    if (_removeLogo) {
      await branding.removeLogo();
    } else if (_pendingLogoPath != null) {
      final err = await branding.setLogoFromPath(_pendingLogoPath!);
      if (err != null) {
        showToast(translate(err));
        return;
      }
    }
    _accentController.text = accent;
    _backgroundController.text = background;
    await branding.save(
      company: _companyController.text,
      phoneValue: _phoneController.text,
      emailValue: _emailController.text,
      websiteValue: _websiteController.text,
      accentValue: accent,
      backgroundValue: background,
    );
    setState(() {
      _pendingLogoPath = null;
      _removeLogo = false;
    });
    showToast(translate('Successful'));
  }

  Future<void> _onClear() async {
    await BrandingModel.current.clear();
    setState(() {
      _companyController.clear();
      _phoneController.clear();
      _emailController.clear();
      _websiteController.clear();
      _accentController.clear();
      _backgroundController.clear();
      _pendingLogoPath = null;
      _removeLogo = false;
    });
    showToast(translate('Successful'));
  }

  @override
  Widget build(BuildContext context) {
    final managed = BrandingModel.current.isManagedByServer;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        _Card(title: 'nd-sec-reports-and-branding', children: [
          if (managed)
            Text(
              translate('Managed by NeoDesk server'),
              style: TextStyle(
                fontSize: _kContentFontSize,
                color: Theme.of(context).colorScheme.primary,
              ),
            ).marginOnly(
                left: _kContentHMargin, right: _kContentHMargin, bottom: 10),
          _field('Company name', kOptionBrandingCompanyName, _companyController),
          _logoSection(),
          _field('Phone', kOptionBrandingPhone, _phoneController),
          _field('Email', kOptionBrandingEmail, _emailController),
          _field('Website', kOptionBrandingWebsite, _websiteController,
              hint: 'https://'),
          _colorField('Accent color', kOptionBrandingAccentColor,
              _accentController, NdColors.light.accent),
          if (!managed)
            Row(
              children: [
                ElevatedButton(
                  onPressed: _onSave,
                  child: Text(translate('Save branding')),
                ),
                const SizedBox(width: 8),
                ElevatedButton(
                  onPressed: _onClear,
                  child: Text(translate('Clear branding')),
                ),
              ],
            ).marginOnly(left: _kContentHMargin, top: 6),
        ]),
      ],
    );
  }
}

class _About extends StatefulWidget {
  const _About({Key? key}) : super(key: key);

  @override
  State<_About> createState() => _AboutState();
}

class _AboutState extends State<_About> {
  String? _result;
  bool _checking = false;
  UpdateCheckResult? _found;

  Future<void> _checkForUpdates() async {
    // Builds the desktop releases don't update (the Companion, branded
    // builds) keep the releases page.
    if (!isUpdatableBuild()) {
      launchUrlString('$kNeoDeskClientRepoUrl/releases');
      return;
    }
    setState(() {
      _checking = true;
      _found = null;
      _result = tr('nd-about-checking');
    });
    final result =
        UpdateCheckResult.parse(await bind.mainGetCommon(key: 'nd-update-check'));
    if (!mounted) return;
    stateGlobal.updateUrl.value =
        result.noticeUrl(stateGlobal.updateUrl.value);
    setState(() {
      _checking = false;
      _found = result.hasUpdate ? result : null;
      _result = result.message();
    });
  }

  void _takeUpdate(UpdateCheckResult found) {
    if (canInstallUpdates()) {
      handleUpdate(found.url!);
    } else {
      launchUrlString(found.url!);
    }
  }

  @override
  Widget build(BuildContext context) {
    return futureBuilder(future: () async {
      return {
        'version': await bind.mainGetVersion(),
        'buildDate': await bind.mainGetBuildDate(),
        'fingerprint': await bind.mainGetFingerprint(),
        'myId': await bind.mainGetMyId(),
      };
    }(), hasData: (data) {
      // Rebuilds when the branding arrives from the server.
      return Obx(() => AboutView(
        facts: AboutFacts(
          version: data['version'].toString(),
          buildDate: data['buildDate'].toString(),
          id: data['myId'].toString(),
          fingerprint: data['fingerprint'].toString(),
        ),
        onViewLicence: () => openLicences(
            licenceFilePath(Platform.resolvedExecutable,
                macOS: Platform.isMacOS),
            exists: (path) => File(path).existsSync(),
            launch: launchUrl),
        onSource: () => launchUrlString(kNeoDeskClientRepoUrl),
        onUpstream: () => launchUrlString(kUpstreamRepoUrl),
        onCommunity: aboutCommunityLink(
            appName: bind.mainGetAppNameSync(),
            companyBranded: BrandingModel.current.hasBranding,
            open: () => openLinkOrShowAddress(kNeoDeskDiscordUrl,
                launch: launchUrlString,
                copy: (url) => Clipboard.setData(ClipboardData(text: url)),
                say: (message) => showToast(message))),
        onCheckUpdates: _checkForUpdates,
        checking: _checking,
        updateResult: _result,
        updateActionLabel:
            _found?.actionLabel(canInstall: canInstallUpdates()),
        onUpdateAction: _found == null ? null : () => _takeUpdate(_found!),
        sourceLabel: kNeoDeskClientRepoUrl.replaceFirst('https://', ''),
        poweredBy: poweredByBadge(),
      ));
    });
  }
}

Widget _Card(
    {required String title,
    required List<Widget> children,
    List<Widget>? title_suffix}) {
  return SettingsSection(
    title: translate(title),
    lead: translateOrNull('$title-lead'),
    trailing: title_suffix,
    children: children,
  );
}

// ignore: non_constant_identifier_names
Widget _OptionCheckBox(
  BuildContext context,
  String label,
  String key, {
  Function(bool)? update,
  bool reverse = false,
  bool enabled = true,
  Icon? checkedIcon,
  bool? fakeValue,
  bool isServer = true,
  bool Function()? optGetter,
  Future<void> Function(String, bool)? optSetter,
  Widget? extra,
  // Says what the setting does also while the administrator manages it
  bool describeManaged = false,
  // A line before the description, null for none; read on every build
  String? Function()? note,
}) {
  getOpt() => optGetter != null
      ? optGetter()
      : (isServer
          ? mainGetBoolOptionSync(key)
          : mainGetLocalBoolOptionSync(key));
  bool value = getOpt();
  final isOptFixed = isOptionFixed(key);
  final managed = isServerManaged(key);
  if (reverse) value = !value;
  var ref = value.obs;
  onChanged(option) async {
    if (option != null) {
      if (reverse) option = !option;
      final setter =
          optSetter ?? (isServer ? mainSetBoolOption : mainSetLocalBoolOption);
      await setter(key, option);
      final readOption = getOpt();
      if (reverse) {
        ref.value = !readOption;
      } else {
        ref.value = readOption;
      }
      update?.call(readOption);
    }
  }

  if (fakeValue != null) {
    ref.value = fakeValue;
    enabled = false;
  }

  final canChange = enabled && !isOptFixed && !managed;
  return Obx(() => SettingsRow(
        label: translate(label),
        description: managed
            ? [
                translate('nd-managed-by-admin'),
                if (describeManaged) translateOrNull('nd-desc:$label'),
              ].nonNulls.join('\n')
            : isOptFixed && BrandingModel.current.hasCompanyName
                ? tr('nd-set-fixed-by',
                    [BrandingModel.current.companyName.value.trim()])
                : [note?.call(), translateOrNull('nd-desc:$label')]
                    .nonNulls
                    .join('\n'),
        enabled: canChange || !enabled,
        control: Row(mainAxisSize: MainAxisSize.min, children: [
          if (extra != null) ...[extra, const SizedBox(width: 12)],
          if (ref.value && checkedIcon != null) ...[
            checkedIcon,
            const SizedBox(width: 8),
          ],
          NdSwitch(
            value: ref.value,
            semanticLabel: translate(label),
            onChanged: canChange ? (v) => onChanged(v) : null,
          ),
        ]),
      ));
}

// ignore: non_constant_identifier_names
Widget _Radio<T>(BuildContext context,
    {required T value,
    required T groupValue,
    required String label,
    required Function(T value)? onChanged,
    bool autoNewLine = true}) {
  final enabled = onChanged != null;
  return MouseRegion(
    cursor: enabled ? SystemMouseCursors.click : SystemMouseCursors.basic,
    child: GestureDetector(
      behavior: HitTestBehavior.opaque,
      onTap: enabled ? () => onChanged(value) : null,
      child: Opacity(
        opacity: enabled ? 1 : 0.45,
        child: Padding(
          padding: const EdgeInsets.symmetric(vertical: 6),
          child: Row(children: [
            NdRadioMark(selected: value == groupValue),
            const SizedBox(width: 10),
            Expanded(
              child: Text(translate(label),
                  overflow: autoNewLine ? null : TextOverflow.ellipsis,
                  style: context.ndText.body),
            ),
          ]),
        ),
      ),
    ),
  );
}

class WaylandCard extends StatefulWidget {
  const WaylandCard({Key? key}) : super(key: key);

  @override
  State<WaylandCard> createState() => _WaylandCardState();
}

class _WaylandCardState extends State<WaylandCard> {
  final restoreTokenKey = 'wayland-restore-token';
  static const _kClearShortcutsInhibitorEventKey =
      'clear-gnome-shortcuts-inhibitor-permission-res';
  final _clearShortcutsInhibitorFailedMsg = ''.obs;
  // Don't show the shortcuts permission reset button for now.
  // Users can change it manually:
  //   "Settings" -> "Apps" -> "RustDesk" -> "Permissions" -> "Inhibit Shortcuts".
  // For resetting(clearing) the permission from the portal permission store, you can
  // use (replace <desktop-id> with the RustDesk desktop file ID):
  //   busctl --user call org.freedesktop.impl.portal.PermissionStore \
  //   /org/freedesktop/impl/portal/PermissionStore org.freedesktop.impl.portal.PermissionStore \
  //   DeletePermission sss "gnome" "shortcuts-inhibitor" "<desktop-id>"
  // On a native install this is typically "rustdesk.desktop"; on Flatpak it is usually
  // the exported desktop ID derived from the Flatpak app-id (e.g. "com.rustdesk.RustDesk.desktop").
  //
  // We may add it back in the future if needed.
  final showResetInhibitorPermission = false;

  @override
  void initState() {
    super.initState();
    if (showResetInhibitorPermission) {
      platformFFI.registerEventHandler(
          _kClearShortcutsInhibitorEventKey, _kClearShortcutsInhibitorEventKey,
          (evt) async {
        if (!mounted) return;
        if (evt['success'] == true) {
          setState(() {});
        } else {
          _clearShortcutsInhibitorFailedMsg.value =
              evt['msg'] as String? ?? translate('nd-set-shortcuts-reset-failed');
        }
      });
    }
  }

  @override
  void dispose() {
    if (showResetInhibitorPermission) {
      platformFFI.unregisterEventHandler(
          _kClearShortcutsInhibitorEventKey, _kClearShortcutsInhibitorEventKey);
    }
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return futureBuilder(
      future: bind.mainHandleWaylandScreencastRestoreToken(
          key: restoreTokenKey, value: "get"),
      hasData: (restoreToken) {
        final hasShortcutsPermission = showResetInhibitorPermission &&
            bind.mainGetCommonSync(
                    key: "has-gnome-shortcuts-inhibitor-permission") ==
                "true";

        final children = [
          if (restoreToken.isNotEmpty)
            _buildClearScreenSelection(context, restoreToken),
          if (hasShortcutsPermission)
            _buildClearShortcutsInhibitorPermission(context),
        ];
        return Offstage(
          offstage: children.isEmpty,
          child: _Card(title: 'Wayland', children: children),
        );
      },
    );
  }

  Widget _buildClearScreenSelection(BuildContext context, String restoreToken) {
    onConfirm() async {
      final msg = await bind.mainHandleWaylandScreencastRestoreToken(
          key: restoreTokenKey, value: "clear");
      gFFI.dialogManager.dismissAll();
      if (msg.isNotEmpty) {
        msgBox(gFFI.sessionId, 'custom-nocancel', 'Error', msg, '',
            gFFI.dialogManager);
      } else {
        setState(() {});
      }
    }

    showConfirmMsgBox() => msgBoxCommon(
            gFFI.dialogManager,
            'Confirmation',
            Text(
              translate('confirm_clear_Wayland_screen_selection_tip'),
            ),
            [
              dialogButton('OK', onPressed: onConfirm),
              dialogButton('Cancel',
                  onPressed: () => gFFI.dialogManager.dismissAll())
            ]);

    return _Button(
      'Clear Wayland screen selection',
      showConfirmMsgBox,
      tip: 'clear_Wayland_screen_selection_tip',
      style: ButtonStyle(
        backgroundColor: WidgetStateProperty.all<Color>(
            Theme.of(context).colorScheme.error.withOpacity(0.75)),
      ),
    );
  }

  Widget _buildClearShortcutsInhibitorPermission(BuildContext context) {
    onConfirm() {
      _clearShortcutsInhibitorFailedMsg.value = '';
      bind.mainSetCommon(
          key: "clear-gnome-shortcuts-inhibitor-permission", value: "");
      gFFI.dialogManager.dismissAll();
    }

    showConfirmMsgBox() => msgBoxCommon(
            gFFI.dialogManager,
            'Confirmation',
            Text(
              translate('confirm-clear-shortcuts-inhibitor-permission-tip'),
            ),
            [
              dialogButton('OK', onPressed: onConfirm),
              dialogButton('Cancel',
                  onPressed: () => gFFI.dialogManager.dismissAll())
            ]);

    return Column(children: [
      Obx(
        () => _clearShortcutsInhibitorFailedMsg.value.isEmpty
            ? Offstage()
            : Align(
                alignment: Alignment.topLeft,
                child: Text(_clearShortcutsInhibitorFailedMsg.value,
                        style: DefaultTextStyle.of(context)
                            .style
                            .copyWith(color: context.nd.danger))
                    .marginOnly(bottom: 10.0)),
      ),
      _Button(
        'Reset keyboard shortcuts permission',
        showConfirmMsgBox,
        tip: 'clear-shortcuts-inhibitor-permission-tip',
        style: ButtonStyle(
          backgroundColor: WidgetStateProperty.all<Color>(
              Theme.of(context).colorScheme.error.withOpacity(0.75)),
        ),
      ),
    ]);
  }
}

// ignore: non_constant_identifier_names
Widget _Button(String label, Function() onPressed,
    {bool enabled = true, String? tip, ButtonStyle? style}) {
  Widget button = NdButton(
    label: translate(label),
    size: NdButtonSize.sm,
    onPressed: enabled ? onPressed : null,
  );
  if (tip != null) {
    button = Tooltip(message: translate(tip), child: button);
  }
  return Padding(
    padding: const EdgeInsets.symmetric(vertical: 6),
    child: Row(children: [button]),
  );
}

Widget _lock(
  bool locked,
  String label,
  Function() onUnlock,
) {
  return Offstage(
    offstage: !locked,
    child: SettingsLockNotice(onUnlock: () => unlockSettings(onUnlock)),
  );
}

/// The Unlock of the locked settings pages: administrator rights, or the
/// unlock PIN when one is set. Either tells the service, which takes the
/// changes of this window to the locked settings from then on. Calls
/// [onUnlock] once it worked.
Future<void> unlockSettings(void Function() onUnlock) async {
  if (!bind.mainIsUnlockPinSet() || isUnlockPinDisabled()) {
    final checked = await bind.mainUnlockSettingsAsAdmin();
    if (isMacOS) {
      await windowManager.show();
    }
    if (checked) {
      onUnlock();
    }
  } else {
    checkUnlockPinDialog(onUnlock);
  }
}

class _CountDownButton extends StatefulWidget {
  _CountDownButton({
    Key? key,
    required this.text,
    required this.second,
    required this.onPressed,
  }) : super(key: key);
  final String text;
  final VoidCallback? onPressed;
  final int second;

  @override
  State<_CountDownButton> createState() => _CountDownButtonState();
}

class _CountDownButtonState extends State<_CountDownButton> {
  bool _isButtonDisabled = false;

  late int _countdownSeconds = widget.second;

  Timer? _timer;

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  void _startCountdownTimer() {
    _timer = Timer.periodic(Duration(seconds: 1), (timer) {
      if (_countdownSeconds <= 0) {
        setState(() {
          _isButtonDisabled = false;
        });
        timer.cancel();
      } else {
        setState(() {
          _countdownSeconds--;
        });
      }
    });
  }

  @override
  Widget build(BuildContext context) {
    return ElevatedButton(
      onPressed: _isButtonDisabled
          ? null
          : () {
              widget.onPressed?.call();
              setState(() {
                _isButtonDisabled = true;
                _countdownSeconds = widget.second;
              });
              _startCountdownTimer();
            },
      child: Text(
        _isButtonDisabled ? '$_countdownSeconds s' : translate(widget.text),
      ),
    );
  }
}

//#endregion

//#region dialogs

void changeSocks5Proxy() async {
  var socks = await bind.mainGetSocks();

  String proxy = '';
  String proxyMsg = '';
  String username = '';
  String password = '';
  if (socks.length == 3) {
    proxy = socks[0];
    username = socks[1];
    password = socks[2];
  }
  var proxyController = TextEditingController(text: proxy);
  var userController = TextEditingController(text: username);
  var pwdController = TextEditingController(text: password);
  RxBool obscure = true.obs;

  // proxy settings
  final isOptFixed = isOptionFixed(kOptionProxyUrl);

  var isInProgress = false;
  gFFI.dialogManager.show((setState, close, context) {
    submit() async {
      setState(() {
        proxyMsg = '';
        isInProgress = true;
      });
      cancel() {
        setState(() {
          isInProgress = false;
        });
      }

      proxy = proxyController.text.trim();
      username = userController.text.trim();
      password = pwdController.text.trim();

      if (proxy.isNotEmpty) {
        String domainPort = proxy;
        if (domainPort.contains('://')) {
          domainPort = domainPort.split('://')[1];
        }
        proxyMsg = addressErrorText(await bind.mainTestIfValidServer(
                server: domainPort, testWithProxy: false)) ??
            '';
        if (proxyMsg.isEmpty) {
          // ignore
        } else {
          cancel();
          return;
        }
      }
      await bind.mainSetSocks(
          proxy: proxy, username: username, password: password);
      close();
    }

    return CustomAlertDialog(
      title: Text(translate('Socks5/Http(s) Proxy')),
      content: ConstrainedBox(
        constraints: const BoxConstraints(minWidth: 500),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                if (!isMobile)
                  ConstrainedBox(
                    constraints: const BoxConstraints(minWidth: 140),
                    child: Align(
                        alignment: Alignment.centerRight,
                        child: Row(
                          children: [
                            Text(
                              translate('Server'),
                            ).marginOnly(right: 4),
                            Tooltip(
                              waitDuration: Duration(milliseconds: 0),
                              message: translate("default_proxy_tip"),
                              child: Icon(
                                NdIcons.help,
                                size: 16,
                                color: Theme.of(context)
                                    .textTheme
                                    .titleLarge
                                    ?.color
                                    ?.withOpacity(0.5),
                              ),
                            ),
                          ],
                        )).marginOnly(right: 10),
                  ),
                Expanded(
                  child: TextField(
                    decoration: InputDecoration(
                      errorText: proxyMsg.isNotEmpty ? proxyMsg : null,
                      errorMaxLines: 3,
                      labelText: isMobile ? translate('Server') : null,
                      helperText:
                          isMobile ? translate("default_proxy_tip") : null,
                      helperMaxLines: isMobile ? 3 : null,
                    ),
                    controller: proxyController,
                    autofocus: true,
                    enabled: !isOptFixed,
                  ).workaroundFreezeLinuxMint(),
                ),
              ],
            ).marginOnly(bottom: 8),
            Row(
              children: [
                if (!isMobile)
                  ConstrainedBox(
                      constraints: const BoxConstraints(minWidth: 140),
                      child: Text(
                        '${translate("Username")}:',
                        textAlign: TextAlign.right,
                      ).marginOnly(right: 10)),
                Expanded(
                  child: TextField(
                    controller: userController,
                    decoration: InputDecoration(
                      labelText: isMobile ? translate('Username') : null,
                    ),
                    enabled: !isOptFixed,
                  ).workaroundFreezeLinuxMint(),
                ),
              ],
            ).marginOnly(bottom: 8),
            Row(
              children: [
                if (!isMobile)
                  ConstrainedBox(
                      constraints: const BoxConstraints(minWidth: 140),
                      child: Text(
                        '${translate("Password")}:',
                        textAlign: TextAlign.right,
                      ).marginOnly(right: 10)),
                Expanded(
                  child: Obx(() => TextField(
                        obscureText: obscure.value,
                        decoration: InputDecoration(
                            labelText: isMobile ? translate('Password') : null,
                            suffixIcon: IconButton(
                                onPressed: () => obscure.value = !obscure.value,
                                icon: Icon(obscure.value
                                    ? NdIcons.hide
                                    : NdIcons.view))),
                        controller: pwdController,
                        enabled: !isOptFixed,
                        maxLength: bind.mainMaxEncryptLen(),
                      ).workaroundFreezeLinuxMint()),
                ),
              ],
            ),
            // NOT use Offstage to wrap LinearProgressIndicator
            if (isInProgress)
              const LinearProgressIndicator().marginOnly(top: 8),
          ],
        ),
      ),
      actions: [
        dialogButton('Cancel', onPressed: close, isOutline: true),
        if (!isOptFixed) dialogButton('OK', onPressed: submit),
      ],
      onSubmit: submit,
      onCancel: close,
    );
  });
}

/// Pairs this computer with [server] using [code] and answers with the
/// core's result (ok, status, message). A pairing that moved the computer
/// to another server signs out of the old one's account.
Future<Map<String, dynamic>> pairWithCode(String server, String code) async {
  final oldApiServer = await bind.mainGetApiServer();
  final res = await bind.mainPairWithCode(server: server, code: code);
  Map<String, dynamic> result = {};
  try {
    result = jsonDecode(res);
  } catch (_) {}
  if (result['ok'] == true) {
    final newApiServer = await bind.mainGetApiServer();
    if (oldApiServer.isNotEmpty &&
        oldApiServer != newApiServer &&
        gFFI.userModel.isLogin) {
      gFFI.userModel.logOut(apiServer: oldApiServer);
    }
  }
  return result;
}

/// Pair with code. A code pairs once: after it worked the fields stay as
/// they were and Close is the only button, so a second Pair can't fail
/// with "The code is wrong or has expired".
void showPairWithCodeDialog(
    {OverlayDialogManager? dialogs,
    Future<Map<String, dynamic>> Function(String server, String code) pair =
        pairWithCode}) async {
  var serverController = TextEditingController();
  var codeController = TextEditingController();
  String message = '';
  bool isError = false;
  var isInProgress = false;
  var paired = false;

  (dialogs ?? gFFI.dialogManager).show((setState, close, context) {
    submit() async {
      if (isInProgress || paired) return;
      setState(() {
        message = '';
        isInProgress = true;
      });
      final result =
          await pair(serverController.text.trim(), codeController.text.trim());
      final ok = result['ok'] == true;
      final status = (result['status'] ?? '').toString();
      final error = (result['message'] ?? '').toString();
      setState(() {
        isInProgress = false;
        isError = !ok;
        paired = ok;
        if (ok && status == 'approved') {
          message = tr('nd-pair-approved');
        } else if (ok) {
          message = tr('nd-pair-waits');
        } else {
          message = pairErrorText(error);
        }
      });
    }

    return CustomAlertDialog(
      title: Text(tr('nd-set-pair-code')),
      content: ConstrainedBox(
        constraints: const BoxConstraints(minWidth: 500),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            TextField(
              controller: serverController,
              decoration: InputDecoration(labelText: translate('Server')),
              autofocus: true,
              enabled: !paired,
            ).workaroundFreezeLinuxMint(),
            TextField(
              controller: codeController,
              decoration: InputDecoration(labelText: translate('Code')),
              enabled: !paired,
            ).workaroundFreezeLinuxMint().marginOnly(top: 8),
            if (message.isNotEmpty)
              Text(
                message,
                style: TextStyle(
                    color:
                        isError ? Theme.of(context).colorScheme.error : null),
              ).marginOnly(top: 12),
            // NOT use Offstage to wrap LinearProgressIndicator
            if (isInProgress)
              const LinearProgressIndicator().marginOnly(top: 8),
          ],
        ),
      ),
      actions: [
        dialogButton('Close', onPressed: close, isOutline: !paired),
        if (!paired)
          dialogButton('nd-pair-button',
              onPressed: isInProgress ? null : submit),
      ],
      onSubmit: paired ? close : submit,
      onCancel: close,
    );
  });
}

//#endregion

/// The client's option that names the organization's rule in force for
/// session approval (src/onboard/companion.rs ORG_APPROVAL_OPTION).
const kOptionNdOrgApproval = 'nd-org-approval';

/// The read-only line on the settings page when the organization's policy
/// decides how sessions are accepted (ask_always, or unattended access for
/// confirmed staff); null when only this computer's own settings decide.
String? orgApprovalLine(String option) =>
    option == 'ask_always' || option == 'vouched'
        ? tr('nd-set-org-approval')
        : null;

/// The service's option with the server's decision about unattended access
/// for this computer (src/onboard/unattended_off.rs OPTION).
const kOptionNdUnattendedAccess = 'nd-unattended-access';

/// The read-only line on the settings page when the server switched
/// unattended access off, so the permanent password lets nobody in; null
/// otherwise. Anything but "on" and none counts as off, as in the service.
String? unattendedOffLine(String option) {
  final value = option.trim();
  return value.isEmpty || value == 'on' ? null : tr('nd-set-unattended-off');
}

/// How it stands with the permanent password the server's console set: "active"
/// while it is in use, "ended" once a move to another server ended it
/// (src/nd_device_password.rs OPTION).
const kOptionNdConsolePassword = 'nd-console-password';

/// That a move to another server ended the password the former one had set,
/// until the computer has another one; null otherwise.
String? consolePasswordEndedLine(String option, {required bool permanentSet}) =>
    option.trim() == 'ended' && !permanentSet
        ? tr('nd-console-password-ended')
        : null;
/// What became of the Wazuh agent a former server managed on this computer:
/// "taken-over" or "removed" until the notice is closed
/// (src/fleet/wazuh/mod.rs NOTICE_OPTION).
const kOptionNdWazuhNotice = 'nd-wazuh-notice';

/// What the window says about it; null when there is nothing to say.
String? wazuhNoticeLine(String option) => switch (option.trim()) {
      'taken-over' => tr('nd-wazuh-taken-over'),
      'removed' => tr('nd-wazuh-removed'),
      _ => null,
    };

bool _hidingShownOn(String key) => hidingOptionShownOn(
    bind.mainGetOptionSync(key: key),
    managed: ndDeviceManaged());

Future<void> _setHiding(String key, bool on) =>
    bind.mainSetOption(key: key, value: hidingOptionValue(on));
