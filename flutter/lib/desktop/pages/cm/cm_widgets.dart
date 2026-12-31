// The connection manager's parts (DESIGN.md, Connection manager) as
// widgets without app state, shared by the app and the screenshot tests.

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/common/widgets/scam_warning.dart';
import 'package:flutter_hbb/consts.dart' show kNdAbuseReportUrl;
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/models/server_model.dart' show Client, ClientType;
import 'package:flutter_hbb/onboarding/joining_view.dart' show formatNdId;
import 'package:url_launcher/url_launcher.dart';
import 'package:flutter_hbb/common/nd_format.dart';

/// The connection manager's title: in quick support the name the quick
/// support window has, in the language of the app (L554).
String cmWindowTitle(String appName, {required bool quickSupport}) =>
    quickSupport ? tr('nd-qs-window-title') : appName;

/// The hoster's branding as the connection window shows it: the name and
/// picture where the main window's title bar shows them, and the "Powered
/// by NeoDesk" badge.
class CmBrand {
  const CmBrand({this.name = '', this.logo, this.poweredBy = false});

  /// NeoDesk's own look: the mark and the window's name, no badge.
  static const none = CmBrand();

  /// The hoster's name; empty shows NeoDesk's own.
  final String name;

  /// The hoster's picture, 18 px high, next to [name].
  final Widget? logo;

  /// Whether the window shows the badge (poweredByBadgeShown).
  final bool poweredBy;

  bool get named => name.isNotEmpty;
}

/// What the window shows of [applied], with [logo] as the hoster's picture
/// when the branding has one. The name and picture follow the main
/// window's title bar, the badge [poweredByBadgeShown]. NeoDesk mode shows
/// neither, whatever is stored.
///
/// [company] is the company the service sent with the session (#820), the
/// one the notification names: it wins over the window's own copy of the
/// branding, which is only as new as the person's last sync. The picture
/// stays out while that copy names another company, since it is that
/// company's picture.
CmBrand cmBrandOf(AppliedBranding applied, {Widget? logo, String? company}) {
  final stored = brandedCompanyName(applied);
  final name = company?.trim() ?? stored;
  return CmBrand(
      name: name,
      logo: name.isEmpty || name != stored ? null : logo,
      poweredBy: poweredByBadgeShown(applied));
}

/// The company the service sent with the sessions in [clients], newest
/// first; null when none sent one.
String? cmSessionCompany(Iterable<Client> clients) {
  for (final c in clients.toList().reversed) {
    if (c.company != null) return c.company;
  }
  return null;
}

/// Opens [kNeoDeskSiteUrl], where the badge leads.
Future<bool> openNeoDeskSite() => _launchExternal(Uri.parse(kNeoDeskSiteUrl));

/// The start of the card's title bar: the hoster's picture and name as the
/// main window shows them, otherwise the mark and [title].
class CmTitleBrand extends StatelessWidget {
  const CmTitleBrand({super.key, required this.brand, required this.title});

  final CmBrand brand;
  final String title;

  @override
  Widget build(BuildContext context) => brand.named
      ? NdTitleBrand(serverName: brand.name, serverLogo: brand.logo)
      : NdTitleBrand(title: title);
}

/// The full badge where the card has room for it; null without one.
Widget? cmPoweredBy(CmBrand brand, {VoidCallback? onOpen}) => brand.poweredBy
    ? NdPoweredBy(onOpen: onOpen ?? () => openNeoDeskSite())
    : null;

/// Whether [peerId] is a NeoDesk ID (digits). The console's web viewer
/// names itself with an id of its own, which means nothing to the person.
bool cmPeerIsDevice(String peerId) =>
    RegExp(r'^\d+$').hasMatch(peerId.replaceAll(' ', ''));

/// Whether a request gets Allow: what the approve mode says, in quick
/// support (password only) a caller the server vouched for (A271), and
/// always when the organization's policy asks the person for every session
/// (ask_always), whatever the approve mode.
bool cmOffersAllow(String approveMode,
        {required bool vouched, bool askAlways = false}) =>
    approveMode != 'password' || vouched || askAlways;

/// Who asks to connect, as the connection manager shows it (A271).
class CmCaller {
  const CmCaller(
      {required this.name,
      required this.line,
      this.lineIsId = false,
      this.unknown = false,
      this.organization = '',
      this.warning});

  /// The name in the header and the title.
  final String name;

  /// The line under the name.
  final String line;

  /// [line] is a NeoDesk ID, set in the mono font.
  final bool lineIsId;

  /// The window does not name the caller: nothing of theirs is shown.
  final bool unknown;

  /// The organization named with a caller the server confirmed: the company
  /// of the server's branding, as in the notification at the start of an
  /// unattended session. Empty for every other caller and without one.
  final String organization;

  /// Shown above the switches when the caller is not confirmed.
  final String? warning;
}

/// [name] with [organization] in brackets; the name alone without one.
String cmWithOrganization(String name, String organization) =>
    organization.isEmpty ? name : '$name ($organization)';

/// The name a caller gives itself without anything in brackets: only the
/// server names an organization ([cmWithOrganization]).
String cmOwnName(String name) =>
    name.split(RegExp(r'[(\[{（［｛]')).first.trim();

/// What the window says about a caller. A caller the server vouched for
/// (A271) has the helper's name the server gave and "From the NeoDesk web
/// console", or "From the NeoDesk app" for a signed-in app the server
/// vouched for on the Companion (A279, [vouchedVia] 'desktop'). A caller
/// the server named without vouching for it, let in with the device
/// password (#673) or waiting for Allow (#1184), [namedVia], is shown the
/// same way; that name is no vouch, and nothing else here treats it as
/// one. Any other caller's ID and name are its own claim: in quick
/// support, and for a caller without a NeoDesk ID, the window calls it
/// unknown; elsewhere a desktop caller keeps its name and ID, and without
/// a name (a managed computer never passes one on) only the ID.
/// Unconfirmed, the window warns before Allow, and in quick support says
/// that only the password lets someone in. [company] is the company the
/// service sent with the session, named with a confirmed caller only.
CmCaller cmCaller(
    {required String name,
    required String peerId,
    required bool vouched,
    required bool quickSupport,
    required bool offersAllow,
    String vouchedVia = '',
    String namedVia = '',
    String? company}) {
  final organization = company?.trim() ?? '';
  if (vouched && name.trim().isNotEmpty) {
    return CmCaller(
        name: name,
        organization: organization,
        line: tr(vouchedVia == 'desktop'
            ? 'nd-cm-from-app'
            : 'nd-cm-from-console'));
  }
  if (namedVia.isNotEmpty && name.trim().isNotEmpty) {
    return CmCaller(
        name: name,
        organization: organization,
        line: tr(
            namedVia == 'desktop' ? 'nd-cm-from-app' : 'nd-cm-from-console'));
  }
  final warning = offersAllow
      ? tr('nd-cm-unknown-warning')
      : quickSupport
          ? tr('nd-cm-password-only')
          : null;
  if (!quickSupport && cmPeerIsDevice(peerId)) {
    final own = cmOwnName(name);
    return CmCaller(
        name: own.isNotEmpty ? own : tr('nd-cm-unknown-caller'),
        line: formatNdId(peerId),
        lineIsId: true,
        unknown: own.isEmpty,
        warning: warning);
  }
  return CmCaller(
      name: tr('nd-cm-unknown-caller'),
      line: tr('nd-cm-not-confirmed'),
      unknown: true,
      warning: warning);
}

/// The line that says the server confirmed who is connected (A271, A279),
/// or named the caller of a password login (#673, [named]), shown under
/// the time once the session runs; null for a caller nobody confirmed.
String? cmConfirmedLine(CmCaller caller,
        {required bool vouched, bool named = false}) =>
    (vouched || named) && !caller.unknown && !caller.lineIsId
        ? caller.line
        : null;

/// Opens the website's abuse page ([kNdAbuseReportUrl]) in the browser.
/// Nothing about the session or the computer goes along in the URL: the
/// page says what to include.
Future<bool> openNdAbuseReport(
        {Future<bool> Function(Uri url) launch = _launchExternal}) =>
    launch(Uri.parse(kNdAbuseReportUrl));

Future<bool> _launchExternal(Uri url) =>
    launchUrl(url, mode: LaunchMode.externalApplication);

/// The window of a request or a session: the body takes the room left, the
/// buttons stay at the foot whatever the body holds, with Report abuse
/// under them and the "Powered by NeoDesk" badge under that when [brand]
/// asks for it.
class CmScreen extends StatelessWidget {
  const CmScreen(
      {super.key,
      required this.body,
      required this.foot,
      required this.onReportAbuse,
      this.brand = CmBrand.none,
      this.onPoweredBy});

  final Widget body;
  final Widget foot;

  /// Report abuse, which opens the website's abuse page.
  final VoidCallback onReportAbuse;

  final CmBrand brand;

  /// The badge's link; null opens [kNeoDeskSiteUrl].
  final VoidCallback? onPoweredBy;

  @override
  Widget build(BuildContext context) {
    final badge = cmPoweredBy(brand, onOpen: onPoweredBy);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Expanded(child: body),
        Container(
          // Under the badge its own clear space is the foot's margin
          padding: EdgeInsets.fromLTRB(20, 16, 20, badge == null ? 8 : 0),
          decoration: BoxDecoration(
              border: Border(top: BorderSide(color: context.nd.rule))),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              foot,
              const SizedBox(height: 4),
              Center(child: CmReportAbuseLink(onPressed: onReportAbuse)),
              if (badge != null) Center(child: badge),
            ],
          ),
        ),
      ],
    );
  }
}

/// Report abuse: a small link to the website's abuse page.
class CmReportAbuseLink extends StatelessWidget {
  const CmReportAbuseLink({super.key, required this.onPressed});

  final VoidCallback onPressed;

  @override
  Widget build(BuildContext context) => NdButton.link(
      label: tr('nd-report-abuse'),
      size: NdButtonSize.sm,
      onPressed: onPressed);
}

class CmPermission {
  const CmPermission({
    required this.label,
    required this.value,
    required this.onChanged,
    this.reason,
  });

  final String label;
  final bool value;

  /// Null when the person may not change it here.
  final ValueChanged<bool>? onChanged;

  /// Why it cannot be changed ("Turned off in Settings").
  final String? reason;
}

/// Avatar, name and the line under it (the ID while asking, the time once
/// connected).
class CmHeader extends StatelessWidget {
  const CmHeader({
    super.key,
    required this.name,
    required this.subtitle,
    this.mono = false,
    this.avatar,
    this.kind,
    this.note,
  });

  final String name;
  final String subtitle;
  final bool mono;
  final Widget? avatar;

  /// A line under the subtitle, such as who confirmed the caller.
  final String? note;

  /// Transfer file, Terminal, View camera, port forward.
  final String? kind;

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    return Row(children: [
      SizedBox(
          width: 48,
          height: 48,
          child: avatar ?? NdAvatar(name: name, size: 48)),
      const SizedBox(width: 14),
      Expanded(
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(name,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: t.heading.copyWith(fontSize: 16)),
            const SizedBox(height: 2),
            Text(subtitle,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: mono
                    ? t.mono.copyWith(fontSize: 13, color: context.nd.textMuted)
                    : t.body.copyWith(color: context.nd.textMuted)),
            if (note != null && note!.isNotEmpty)
              Text(note!,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: t.small.copyWith(color: context.nd.textMuted)),
            if (kind != null && kind!.isNotEmpty)
              Text(kind!, style: t.small),
          ],
        ),
      ),
    ]);
  }
}

/// The switches of what the person may do, 38 px rows with rules.
class CmPermissionList extends StatelessWidget {
  const CmPermissionList({super.key, required this.items, this.heading});
  final List<CmPermission> items;
  final String? heading;

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (heading != null) ...[
          Text(heading!,
              style: t.label.copyWith(
                  fontWeight: FontWeight.w600, color: c.textMuted)),
          const SizedBox(height: 6),
        ],
        for (var i = 0; i < items.length; i++)
          Tooltip(
            message: items[i].onChanged == null ? (items[i].reason ?? '') : '',
            child: Container(
              constraints: const BoxConstraints(minHeight: 38),
              decoration: BoxDecoration(
                border: i == items.length - 1
                    ? null
                    : Border(bottom: BorderSide(color: c.rule)),
              ),
              child: Row(children: [
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      Text(items[i].label,
                          style: t.body.copyWith(fontSize: 15, height: 22 / 15)),
                      if (items[i].onChanged == null &&
                          (items[i].reason ?? '').isNotEmpty)
                        Text(items[i].reason!, style: t.small),
                    ],
                  ),
                ),
                NdSwitch(
                  value: items[i].value,
                  onChanged: items[i].onChanged,
                  semanticLabel: items[i].label,
                ),
              ]),
            ),
          ),
      ],
    );
  }
}

/// The body of a request: header, title, note, a warning about a caller
/// nobody confirmed (the scam warning while it is due), and the switches.
///
/// When the request arrives, the screen reader says who wants to connect.
/// With [focusOnArrival] the title also takes keyboard focus, so Tab goes on
/// to the switches and the buttons. The title is not a button: Enter there
/// does nothing, so typing that was meant for another window cannot allow a
/// connection.
///
/// The title draws its focus ring only when the user moved focus there, or
/// when the system asks for visible focus (a screen reader or high contrast
/// is on). Focus given on arrival alone shows no ring.
class CmRequestBody extends StatefulWidget {
  const CmRequestBody({
    super.key,
    required this.header,
    required this.name,
    required this.permissions,
    this.organization = '',
    this.warning,
    this.scamWarning = false,
    this.sessionType = ClientType.remote,
    this.switchSides = false,
    this.focusOnArrival = false,
  });

  final Widget header;
  final String name;

  /// The confirmed caller's organization, next to the name in the title.
  final String organization;
  final List<CmPermission> permissions;
  final String? warning;

  /// Shows the scam warning in place of [warning].
  final bool scamWarning;

  /// The kind of session asked for: the scam warning words it for it.
  final ClientType sessionType;

  /// The caller wants this computer to control theirs.
  final bool switchSides;
  final bool focusOnArrival;

  @override
  State<CmRequestBody> createState() => _CmRequestBodyState();
}

class _CmRequestBodyState extends State<CmRequestBody> {
  final _titleFocus = FocusNode(debugLabel: 'connection request');
  bool _focused = false;

  /// True while the title holds the focus it was given on arrival.
  bool _arrivalFocus = false;

  String get _sentence => tr(
      widget.switchSides ? 'nd-cm-switch-title' : 'nd-cm-request-title',
      [cmWithOrganization(widget.name, widget.organization)]);

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      if (widget.focusOnArrival) {
        _arrivalFocus = true;
        _titleFocus.requestFocus();
      }
      ndAnnounce(context, _sentence, assertive: true);
    });
  }

  @override
  void dispose() {
    _titleFocus.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    final name = widget.name;
    final title = Text(_sentence, style: t.titleMd);
    final systemWantsRing = (MediaQuery.maybeAccessibleNavigationOf(context) ??
            false) ||
        (MediaQuery.maybeHighContrastOf(context) ?? false);
    final showRing = _focused && (!_arrivalFocus || systemWantsRing);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        widget.header,
        const SizedBox(height: 16),
        Focus(
          focusNode: _titleFocus,
          onFocusChange: (f) => setState(() {
            _focused = f;
            if (!f) _arrivalFocus = false;
          }),
          child: Semantics(
            header: true,
            child: showRing ? NdFocusRing(child: title) : title,
          ),
        ),
        if (!widget.switchSides) ...[
          const SizedBox(height: 6),
          Text(tr('nd-cm-request-note'), style: t.small),
        ],
        if (widget.scamWarning) ...[
          const SizedBox(height: 12),
          NdScamWarning(type: widget.sessionType),
        ] else if ((widget.warning ?? '').isNotEmpty) ...[
          const SizedBox(height: 12),
          NdNotice(text: widget.warning!, tone: NdTone.warning),
        ],
        if (widget.permissions.isNotEmpty) ...[
          const SizedBox(height: 14),
          CmPermissionList(
              heading: tr('nd-cm-may', [name]), items: widget.permissions),
        ],
      ],
    );
  }
}

/// The foot of a request: Decline, Allow, and Allow with administrator
/// rights when that is possible.
class CmRequestActions extends StatelessWidget {
  const CmRequestActions({
    super.key,
    required this.onDecline,
    this.onAllow,
    this.onAllowElevated,
    this.allowLabel,
  });

  final VoidCallback onDecline;

  /// Null when only the password lets someone in.
  final VoidCallback? onAllow;
  final VoidCallback? onAllowElevated;

  /// Allow's label when it says more than Allow (the scam warning's "I
  /// understand, allow").
  final String? allowLabel;

  @override
  Widget build(BuildContext context) {
    return Column(mainAxisSize: MainAxisSize.min, children: [
      Row(children: [
        Expanded(
          child: NdButton(
              label: translate('Decline'),
              size: NdButtonSize.lg,
              block: true,
              onPressed: onDecline),
        ),
        if (onAllow != null) ...[
          const SizedBox(width: 8),
          Expanded(
            child: NdButton.primary(
                label: allowLabel ?? tr('nd-allow'),
                size: NdButtonSize.lg,
                block: true,
                onPressed: onAllow),
          ),
        ],
      ]),
      if (onAllowElevated != null) ...[
        const SizedBox(height: 12),
        NdButton.link(
            label: tr('nd-cm-allow-elevated'), onPressed: onAllowElevated),
      ],
    ]);
  }
}

/// Access, Chat and Files under the header once connected.
enum CmTab { access, chat, files }

class CmTabs extends StatelessWidget {
  const CmTabs({super.key, required this.value, required this.onChanged,
      this.showAccess = true, this.showFiles = true, this.unread = 0});
  final CmTab value;
  final ValueChanged<CmTab> onChanged;

  /// A file transfer has no switches: no Access tab.
  final bool showAccess;
  final bool showFiles;
  final int unread;

  @override
  Widget build(BuildContext context) {
    return NdTabs<CmTab>(
      gap: 24,
      tabs: [
        if (showAccess) NdTab(CmTab.access, tr('nd-cm-tab-access')),
        NdTab(CmTab.chat,
            unread > 0 ? '${translate('Chat')} ($unread)' : translate('Chat')),
        if (showFiles) NdTab(CmTab.files, tr('nd-cm-tab-files')),
      ],
      value: value,
      onChanged: onChanged,
    );
  }
}

/// The tab a card shows for the one chosen: a file transfer has no Access
/// tab and opens on Files, a camera has no Files tab.
CmTab cmShownTab(CmTab chosen, {bool file = false, bool camera = false}) {
  if (file && chosen == CmTab.access) return CmTab.files;
  if (camera && chosen == CmTab.files) return CmTab.access;
  return chosen;
}

/// The room under the tabs: the switches, the chat or the files. Each tab
/// has the whole room, so the window keeps its size when the tab changes.
class CmTabBody extends StatelessWidget {
  const CmTabBody({
    super.key,
    required this.tab,
    required this.access,
    required this.chat,
    required this.files,
  });

  final CmTab tab;
  final List<CmPermission> access;
  final WidgetBuilder chat;
  final WidgetBuilder files;

  @override
  Widget build(BuildContext context) => switch (tab) {
        // The list scrolls at full width, so its scrollbar runs along the
        // window's edge and not over the switches.
        CmTab.access => SingleChildScrollView(
            padding: const EdgeInsets.fromLTRB(20, 4, 20, 12),
            child: CmPermissionList(items: access),
          ),
        CmTab.chat => chat(context),
        CmTab.files => files(context),
      };
}

/// "Connected for 12 min" or "Connected for 1 hr 20 min", in whole
/// minutes and at least one, so the line changes once a minute.
String cmConnectedFor(Duration d) {
  final minutes = d.inMinutes < 1 ? 1 : d.inMinutes;
  return tr(
      'nd-cm-connected-for', [NdFormat.duration(Duration(minutes: minutes))]);
}

/// What the connection window shows: the card (requests, the switches, the
/// tabs of several people), the bar at the top of the screen during a
/// session, or the bar with the chat or the files open under it.
enum CmShape { card, bar, barPanel }

/// The window around the bar: wide enough for the bar and its shadow, and
/// taller with a panel open under it.
const kCmBarWindow = Size(760, 64);
const kCmBarWindowPanel = Size(760, 64 + 8 + 400);

/// The bar's window when the bar also shows the hoster's name or the
/// "Powered by NeoDesk" line (cmBarWide).
const kCmBarWindowWide = Size(1000, 64);
const kCmBarWindowWidePanel = Size(1000, 64 + 8 + 400);

/// Whether the bar of [brand] needs the wide window: the hoster's name, the
/// badge's line and the note that the session is recorded take room next
/// to the sentence.
bool cmBarWide(CmBrand brand, {bool recorded = false}) =>
    brand.named || brand.poweredBy || recorded;

/// The connection window during a session: the [bar] while [barAllowed]
/// (someone was let in and nobody waits for Allow), the [card] once the
/// person expands the bar, and the bar again when they collapse the card.
/// A session that is let in starts as the bar. When [news] rises, the card
/// opens to say it. The card stays built while the bar shows, so its timers
/// and state carry on, but it takes no focus.
class CmBarOrCard extends StatefulWidget {
  const CmBarOrCard({
    super.key,
    required this.barAllowed,
    required this.bar,
    required this.card,
    this.panelOpen = false,
    this.news = 0,
    this.onShape,
  });

  final bool barAllowed;

  /// How many things the card has to say that the bar can't.
  final int news;

  /// The bar; Expand calls the callback.
  final Widget Function(VoidCallback expand) bar;

  /// The card; the callback collapses it into the bar, null when there is
  /// no bar to collapse into.
  final Widget Function(VoidCallback? collapse) card;

  /// The bar has the chat or the files open under it.
  final bool panelOpen;

  /// The shape after each build, for the window around it.
  final ValueChanged<CmShape>? onShape;

  @override
  State<CmBarOrCard> createState() => _CmBarOrCardState();
}

class _CmBarOrCardState extends State<CmBarOrCard> {
  bool _expanded = false;

  @override
  void didUpdateWidget(covariant CmBarOrCard old) {
    super.didUpdateWidget(old);
    if (!old.barAllowed && widget.barAllowed) _expanded = false;
    if (widget.news > old.news) _expanded = true;
  }

  CmShape get _shape => !widget.barAllowed || _expanded
      ? CmShape.card
      : widget.panelOpen
          ? CmShape.barPanel
          : CmShape.bar;

  @override
  Widget build(BuildContext context) {
    final shape = _shape;
    if (widget.onShape != null) {
      WidgetsBinding.instance
          .addPostFrameCallback((_) => widget.onShape?.call(shape));
    }
    final bar = shape != CmShape.card;
    final card = widget.card(
        widget.barAllowed ? () => setState(() => _expanded = false) : null);
    // The card stays built while the bar shows, so its timers, tabs and
    // state carry on. It takes no focus, and CmCardOnScreen tells its chat
    // to leave its text field out while off screen, so the bar's chat owns
    // the one focus node they share (chatModel) and takes keys (#517).
    return Stack(children: [
      Positioned.fill(
        child: Offstage(
          offstage: bar,
          child: ExcludeFocus(
            excluding: bar,
            child: CmCardOnScreen(onScreen: !bar, child: card),
          ),
        ),
      ),
      if (bar)
        Positioned.fill(
            child: widget.bar(() => setState(() => _expanded = true))),
    ]);
  }
}

/// Tells the card's subtree whether the card is the shape on screen. The
/// card's chat builds its text field only when on screen, so an off-screen
/// card kept mounted behind the bar doesn't hold the focus node it shares
/// with the bar's chat (#517). Absent (outside a card), it reads as on screen.
class CmCardOnScreen extends InheritedWidget {
  const CmCardOnScreen(
      {super.key, required this.onScreen, required super.child});

  final bool onScreen;

  static bool of(BuildContext context) =>
      context.dependOnInheritedWidgetOfExactType<CmCardOnScreen>()?.onScreen ??
      true;

  @override
  bool updateShouldNotify(CmCardOnScreen old) => onScreen != old.onScreen;
}

/// Says above Elevate that it ended without administrator rights.
class CmElevationFailed extends StatelessWidget {
  const CmElevationFailed({super.key});

  @override
  Widget build(BuildContext context) => Semantics(
        container: true,
        liveRegion: true,
        child: Padding(
          padding: const EdgeInsets.only(bottom: 8),
          child: Text(tr('nd-cm-elevate-failed'),
              style: context.ndText.small.copyWith(color: context.nd.danger)),
        ),
      );
}

/// The bar's sentence, with the part to set in bold.
class CmBarText {
  const CmBarText(this.sentence, {this.name = '', this.organization = ''});
  final String sentence;
  final String name;

  /// The organization the sentence names with [name]; empty for none.
  final String organization;
}

/// What one person does on this computer, as the bar says it: the most
/// the connections of theirs that run allow, control first.
enum CmBarActivity { control, view, terminal, files, camera, tunnel }

String _barSentenceKey(CmBarActivity activity) => switch (activity) {
      CmBarActivity.control => 'nd-qs-bar-viewing',
      CmBarActivity.view => 'nd-cm-bar-view',
      CmBarActivity.terminal => 'nd-cm-bar-terminal',
      CmBarActivity.files => 'nd-cm-bar-files',
      CmBarActivity.camera => 'nd-cm-bar-camera',
      CmBarActivity.tunnel => 'nd-cm-bar-tunnel',
    };

/// The bar's sentence for the people connected now, each named as the
/// window names them (cmCaller) and counted once however many connections
/// they have: what one person does ([activity]: "<name> is viewing and
/// controlling your computer", "<name> is viewing your screen", files, a
/// terminal, the camera or a tunnel), or how many people are connected.
/// The sentence stays the same while they use the mouse and keyboard, so
/// the bar doesn't change size under them. A session that is recorded says
/// so after it. [organization] is the one person's, when the server
/// confirmed them (cmBarOrganization).
CmBarText cmBarText(List<String> names,
    {bool recorded = false,
    CmBarActivity activity = CmBarActivity.control,
    String organization = ''}) {
  final note = recorded ? '. ${tr('nd-recording-recorded')}' : '';
  if (names.length > 1) {
    return CmBarText(
        tr('nd-cm-bar-count', [NdFormat.number(names.length)]) + note);
  }
  final name = names.isEmpty ? '' : names.first;
  return CmBarText(
      tr(_barSentenceKey(activity),
              [cmWithOrganization(name, organization)]) +
          note,
      name: name,
      organization: organization);
}

/// The card's notice while the session is recorded, as long as it is.
class CmRecordedNotice extends StatelessWidget {
  const CmRecordedNotice({super.key});

  @override
  Widget build(BuildContext context) => NdNotice(
      text: tr('nd-recording-recorded'),
      icon: NdIcons.videocam,
      tone: NdTone.warning);
}

/// The bar at the top of the screen during a session: drag handle, the
/// mark (or the hoster's picture and name, the name only when the sentence
/// doesn't name the same organization), who is connected, the "Powered
/// by NeoDesk" line when [brand] asks for it, Files once files move, Chat,
/// Stop and Expand. When it appears, the screen reader says who is on the
/// computer.
class CmSessionBar extends StatefulWidget {
  const CmSessionBar({
    super.key,
    required this.text,
    required this.onStop,
    required this.onExpand,
    this.onChat,
    this.onFiles,
    this.filesLabel,
    this.filesOpen = false,
    this.onDrag,
    this.onAcceptCall,
    this.onDismissCall,
    this.brand = CmBrand.none,
    this.onPoweredBy,
  });

  final CmBrand brand;

  /// The badge's link; null opens [kNeoDeskSiteUrl].
  final VoidCallback? onPoweredBy;

  final CmBarText text;
  final VoidCallback onStop;
  final VoidCallback onExpand;

  /// Accept and dismiss a voice call ringing now (incomingVoiceCall), the
  /// same Accept and Dismiss the card shows. Both null leaves them out: no
  /// call is waiting, so the person need not expand the bar to answer.
  final VoidCallback? onAcceptCall;
  final VoidCallback? onDismissCall;

  /// Null leaves Chat out (nobody to chat with).
  final VoidCallback? onChat;

  /// Null leaves Files out: no files moved yet.
  final VoidCallback? onFiles;
  final String? filesLabel;
  final bool filesOpen;

  /// Starts moving the window (the drag handle).
  final VoidCallback? onDrag;

  @override
  State<CmSessionBar> createState() => _CmSessionBarState();
}

class _CmSessionBarState extends State<CmSessionBar> {
  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted) ndAnnounce(context, widget.text.sentence, assertive: true);
    });
  }

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    final brand = widget.brand;
    final brandInSentence =
        brand.named && brand.name == widget.text.organization;
    final sentence = widget.text.sentence;
    final name = widget.text.name;
    // The name in bold inside the translated sentence
    final i = name.isEmpty ? -1 : sentence.indexOf(name);
    final style = t.body.copyWith(fontSize: 15, height: 22 / 15);
    final text = i < 0
        ? Text(sentence,
            style: style, maxLines: 1, overflow: TextOverflow.ellipsis)
        : Text.rich(
            TextSpan(style: style, children: [
              TextSpan(text: sentence.substring(0, i)),
              TextSpan(
                  text: name,
                  style: const TextStyle(fontWeight: FontWeight.w600)),
              TextSpan(text: sentence.substring(i + name.length)),
            ]),
            maxLines: 1,
            overflow: TextOverflow.ellipsis);
    return Container(
      height: 44,
      padding: const EdgeInsets.only(left: 4, right: 4),
      decoration: BoxDecoration(
        color: c.bgFloat,
        borderRadius: NdSize.r,
        border: Border.all(color: c.rule),
        boxShadow: c.shadowFloat,
      ),
      child: Row(mainAxisSize: MainAxisSize.min, children: [
        GestureDetector(
          onPanStart: widget.onDrag == null ? null : (_) => widget.onDrag!(),
          child: MouseRegion(
            cursor: SystemMouseCursors.move,
            child: Padding(
              padding: const EdgeInsets.symmetric(horizontal: 4),
              child: Icon(NdIcons.dragIndicator, size: 18, color: c.textMuted),
            ),
          ),
        ),
        const SizedBox(width: 4),
        if (!brand.named || (brandInSentence && brand.logo == null)) ...[
          const NdLogoMark(size: 18),
          const SizedBox(width: 10),
        ] else if (brandInSentence) ...[
          SizedBox(height: 18, width: 18, child: brand.logo),
          const SizedBox(width: 10),
        ] else ...[
          if (brand.logo != null) ...[
            SizedBox(height: 18, width: 18, child: brand.logo),
            const SizedBox(width: 8),
          ],
          ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 160),
            child: Text(brand.name,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: t.label.copyWith(fontWeight: FontWeight.w600)),
          ),
          const SizedBox(width: 12),
          Container(width: 1, height: 20, color: c.rule),
          const SizedBox(width: 12),
        ],
        Flexible(child: text),
        const SizedBox(width: 14),
        if (brand.poweredBy) ...[
          NdPoweredBy(
              form: NdPoweredByForm.compact,
              onOpen: widget.onPoweredBy ?? () => openNeoDeskSite()),
          const SizedBox(width: 14),
        ],
        if (widget.onFiles != null) ...[
          NdButton(
              label: widget.filesLabel ?? tr('nd-qs-files'),
              icon: widget.filesOpen ? NdIcons.folderOpen : NdIcons.folder,
              size: NdButtonSize.sm,
              onPressed: widget.onFiles),
          const SizedBox(width: 8),
        ],
        if (widget.onChat != null) ...[
          NdButton(
              label: translate('Chat'),
              size: NdButtonSize.sm,
              onPressed: widget.onChat),
          const SizedBox(width: 8),
        ],
        if (widget.onAcceptCall != null && widget.onDismissCall != null) ...[
          NdButton.primary(
              label: translate('Accept'),
              icon: NdIcons.call,
              size: NdButtonSize.sm,
              // What accepting does, so the button's meaning is clear even
              // where the bar's text is cut short
              tooltip: translate('android_new_voice_call_tip'),
              onPressed: widget.onAcceptCall),
          const SizedBox(width: 8),
          NdButton(
              label: translate('Dismiss'),
              icon: NdIcons.phoneDisabled,
              kind: NdButtonKind.dangerQuiet,
              size: NdButtonSize.sm,
              tooltip: tr('nd-tb-voice-call'),
              onPressed: widget.onDismissCall),
          const SizedBox(width: 8),
        ],
        NdButton(
            label: tr('nd-stop'),
            size: NdButtonSize.sm,
            kind: NdButtonKind.danger,
            onPressed: widget.onStop),
        const SizedBox(width: 4),
        NdIconButton(
            icon: NdIcons.expandMore,
            tooltip: tr('nd-cm-bar-expand'),
            color: c.text,
            iconSize: 20,
            onPressed: widget.onExpand),
      ]),
    );
  }
}

/// The chat or the files under the bar: a title with Close over [child].
class CmBarPanel extends StatelessWidget {
  const CmBarPanel({
    super.key,
    required this.title,
    required this.onClose,
    required this.child,
    this.closeFocusable = true,
  });

  final String title;
  final VoidCallback onClose;
  final Widget child;

  /// False keeps Close out of the keyboard's reach (keys a remote computer
  /// types can reach the window while the chat is open).
  final bool closeFocusable;

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    return Container(
      width: 400,
      height: 388,
      decoration: BoxDecoration(
        color: c.bgFloat,
        borderRadius: NdSize.r,
        border: Border.all(color: c.rule),
        boxShadow: c.shadowFloat,
      ),
      clipBehavior: Clip.antiAlias,
      child: Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
        Padding(
          padding: const EdgeInsets.fromLTRB(14, 10, 8, 10),
          child: Row(children: [
            Expanded(
                child: Semantics(
                    header: true,
                    child: Text(title,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: context.ndText.heading))),
            ExcludeFocus(
              excluding: !closeFocusable,
              child: NdIconButton(
                  icon: NdIcons.close,
                  tooltip: translate('Close'),
                  color: c.text,
                  iconSize: 20,
                  onPressed: onClose),
            ),
          ]),
        ),
        const NdRule(),
        Expanded(child: child),
      ]),
    );
  }
}

/// The bar window's content: the bar at the top, a panel under it, and
/// nothing else on the transparent window.
class CmBarWindow extends StatefulWidget {
  const CmBarWindow({super.key, required this.bar, this.panel, this.onParts});
  final Widget bar;
  final Widget? panel;

  /// Hears where the bar and the panel are in the window whenever that
  /// changes, and an empty list when the bar goes.
  final void Function(List<Rect> parts)? onParts;

  @override
  State<CmBarWindow> createState() => _CmBarWindowState();
}

class _CmBarWindowState extends State<CmBarWindow> {
  final _bar = GlobalKey(), _panel = GlobalKey();
  List<Rect> _parts = const [];

  /// After every frame that laid the bar out again.
  void _tellParts() {
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      final parts = [
        for (final key in [_bar, _panel])
          if (key.currentContext?.findRenderObject() case RenderBox box
              when box.hasSize)
            box.localToGlobal(Offset.zero) & box.size,
      ];
      if (listEquals(parts, _parts)) return;
      _parts = parts;
      widget.onParts?.call(parts);
    });
  }

  @override
  void dispose() {
    widget.onParts?.call(const []);
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final panel = widget.panel;
    Widget part(GlobalKey key, Widget child) =>
        NotificationListener<SizeChangedLayoutNotification>(
          onNotification: (_) {
            _tellParts();
            return true;
          },
          child: SizeChangedLayoutNotifier(
              child: KeyedSubtree(key: key, child: child)),
        );
    // The window's size moves the bar, too
    MediaQuery.sizeOf(context);
    _tellParts();
    return Material(
      type: MaterialType.transparency,
      child: Align(
        alignment: Alignment.topCenter,
        child: Padding(
          padding: const EdgeInsets.fromLTRB(16, 8, 16, 12),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              part(_bar, widget.bar),
              if (panel != null) ...[
                const SizedBox(height: 8),
                part(_panel, panel),
              ],
            ],
          ),
        ),
      ),
    );
  }
}
