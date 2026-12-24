// The parts of Home (DESIGN.md, Home) as widgets without app state, so the
// app and the screenshot tests draw the same thing.

import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:get/get.dart' show Obx;
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/models/server_sign_out.dart';
import 'package:flutter_hbb/onboarding/joining_view.dart' show formatNdId;

/// Two columns: this computer (392) and connect (the rest), 48 apart.
/// Incoming-only clients show the left column alone, centred; outgoing-only
/// clients the right one alone.
class HomeLayout extends StatelessWidget {
  const HomeLayout({super.key, this.left, this.right});
  final Widget? left;
  final Widget? right;

  static const double columnWidth = 392;
  static const EdgeInsets singlePadding =
      EdgeInsets.symmetric(vertical: 32, horizontal: 40);

  /// The room the left column alone needs, padding included, for a column
  /// of [columnHeight]. The window of an incoming-only client takes this
  /// size; the width is fixed, so a column measured in a narrow window
  /// never makes the next window narrower.
  static Size singleColumnSize(double columnHeight) => Size(
      columnWidth + singlePadding.horizontal,
      columnHeight + singlePadding.vertical);

  @override
  Widget build(BuildContext context) {
    if (right == null) {
      return Center(
        child: SingleChildScrollView(
          padding: singlePadding,
          child: SizedBox(width: columnWidth, child: left),
        ),
      );
    }
    return Padding(
      padding: const EdgeInsets.fromLTRB(40, 32, 40, 0),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (left != null) ...[
            SizedBox(width: columnWidth, child: left),
            const SizedBox(width: 48),
          ],
          Expanded(child: right!),
        ],
      ),
    );
  }
}

class HomeSupportContact {
  const HomeSupportContact({
    required this.company,
    this.phone = '',
    this.email = '',
    this.website = '',
    this.onPhone,
    this.onEmail,
    this.onWebsite,
  });

  final String company;
  final String phone;
  final String email;
  final String website;
  final VoidCallback? onPhone;
  final VoidCallback? onEmail;
  final VoidCallback? onWebsite;

  bool get isEmpty => phone.isEmpty && email.isEmpty && website.isEmpty;
}

class HomeStatus {
  const HomeStatus(this.kind, this.text, {this.linkLabel, this.onLink});
  final NdStatusKind kind;
  final String text;
  final String? linkLabel;
  final VoidCallback? onLink;
}

/// The left column: status, notices, the ID and password panel, the hint
/// and the server's contact details.
class ThisComputerColumn extends StatefulWidget {
  const ThisComputerColumn({
    super.key,
    required this.id,
    required this.status,
    this.password,
    this.permanentOnly = false,
    this.onlyClick = false,
    this.notices = const [],
    this.support,
    this.onNewPassword,
    this.revealPassword = false,
    this.statusWidget,
    this.footer,
    this.unavailable = false,
    this.chat,
    this.poweredBy,
  });

  final String id;
  final HomeStatus status;

  /// Replaces the status line drawn from [status] (the app's live status).
  final Widget? statusWidget;

  /// Below everything else (Quit in incoming-only clients).
  final Widget? footer;

  /// The one-time password; null hides the password row.
  final String? password;

  /// Only the permanent password works: it is never shown.
  final bool permanentOnly;

  /// Security, How someone gets in is Only Allow.
  final bool onlyClick;
  final List<Widget> notices;
  final HomeSupportContact? support;
  final Future<void> Function()? onNewPassword;

  /// Start with the password shown (screenshots).
  final bool revealPassword;

  /// The service isn't running, so nobody can connect with the ID and
  /// password: they are greyed and can't be copied (the status line says
  /// why).
  final bool unavailable;

  /// The way to the chat with support, below the hint (NdChatEntry).
  final Widget? chat;

  /// The "Powered by NeoDesk" badge (NdPoweredBy), below the server's
  /// contact details.
  final Widget? poweredBy;

  @override
  State<ThisComputerColumn> createState() => _ThisComputerColumnState();
}

class _ThisComputerColumnState extends State<ThisComputerColumn> {
  late bool _shown = widget.revealPassword;
  Timer? _hideTimer;

  @override
  void dispose() {
    _hideTimer?.cancel();
    super.dispose();
  }

  Future<void> _newPassword() async {
    await widget.onNewPassword?.call();
    if (!mounted) return;
    setState(() => _shown = true);
    _hideTimer?.cancel();
    _hideTimer = Timer(const Duration(seconds: 10), () {
      if (mounted) setState(() => _shown = false);
    });
  }

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    final st = widget.status;
    final showPassword = !widget.onlyClick && widget.password != null;

    Widget statusLine = widget.statusWidget ?? HomeStatusLine(status: st);

    final panel = NdPanel(
      padding: const EdgeInsets.all(24),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(children: [
            Expanded(
                child: Text(tr('nd-home-id'),
                    style: t.body.copyWith(color: c.textMuted))),
            NdCopyButton(
              value: () => widget.id.replaceAll(' ', ''),
              label: tr('nd-copy'),
              copiedLabel: translate('Copied'),
            ),
          ]),
          const SizedBox(height: 6),
          SelectableText(formatNdId(widget.id), style: t.id),
          if (showPassword || widget.permanentOnly) ...[
            const SizedBox(height: 16),
            const NdRule(),
            const SizedBox(height: 14),
            Row(children: [
              Expanded(
                child: Text(
                    widget.permanentOnly
                        ? tr('nd-home-permanent-password')
                        : tr('nd-home-one-time-password'),
                    style: t.body.copyWith(color: c.textMuted)),
              ),
              if (!widget.permanentOnly) ...[
                NdButton(
                  label: _shown ? tr('nd-hide') : tr('nd-show'),
                  size: NdButtonSize.sm,
                  onPressed: () => setState(() => _shown = !_shown),
                ),
                const SizedBox(width: 8),
                NdCopyButton(
                  value: () => widget.password ?? '',
                  label: tr('nd-copy'),
                  copiedLabel: translate('Copied'),
                ),
              ],
            ]),
            const SizedBox(height: 8),
            Text(
              _shown && !widget.permanentOnly
                  ? (widget.password ?? '')
                  : '•' * ((widget.password ?? '').length.clamp(6, 12)),
              style: t.password,
            ),
            if (!widget.permanentOnly && widget.onNewPassword != null) ...[
              const SizedBox(height: 10),
              NdButton.link(
                  label: tr('nd-home-new-password'), onPressed: _newPassword),
            ],
          ],
        ],
      ),
    );

    final support = widget.support;
    // [badge] false leaves the badge to the caller, which pins it
    List<Widget> children(Widget gap, {bool badge = true}) => [
      Text(tr('nd-home-this-computer'), style: t.title),
      const SizedBox(height: 6),
      statusLine,
      const SizedBox(height: 20),
      for (final n in widget.notices) ...[n, const SizedBox(height: 16)],
      IgnorePointer(
        ignoring: widget.unavailable,
        child: Opacity(
            opacity: widget.unavailable ? 0.4 : 1, child: panel),
      ),
      if (!widget.unavailable) ...[
        const SizedBox(height: 16),
        Text(
          widget.onlyClick
              ? tr('nd-home-hint-click')
              : tr('nd-home-hint'),
          style: t.small,
        ),
      ],
      if (widget.chat != null) widget.chat!,
      gap,
      if (support != null && !support.isEmpty) ...[
        const SizedBox(height: 32),
        const NdRule(),
        const SizedBox(height: 20),
        Text(tr('nd-home-help-from', [support.company]),
            style: t.heading),
        const SizedBox(height: 10),
        if (support.phone.isNotEmpty)
          _ContactRow(
              icon: NdIcons.call,
              text: support.phone,
              onTap: support.onPhone),
        if (support.email.isNotEmpty)
          _ContactRow(
              icon: NdIcons.mail,
              text: support.email,
              link: true,
              onTap: support.onEmail),
        if (support.website.isNotEmpty)
          _ContactRow(
              icon: NdIcons.language,
              text: support.website,
              link: true,
              onTap: support.onWebsite),
      ],
      if (badge && widget.poweredBy != null) ...[
        const SizedBox(height: 14),
        widget.poweredBy!,
      ],
      if (widget.footer != null) ...[
        const SizedBox(height: 16),
        widget.footer!,
      ],
      SizedBox(height: badge || widget.poweredBy == null ? 20 : 14),
        ];
    return LayoutBuilder(builder: (context, box) {
      // Alone on an incoming-only Home the column sits in a scroll view
      // and has no height to fill. IntrinsicHeight would size it from
      // its children's intrinsic heights, which notices and the QR code
      // report too small, and the window takes the column's size.
      if (!box.hasBoundedHeight) {
        return Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          mainAxisSize: MainAxisSize.min,
          children: children(const SizedBox.shrink()),
        );
      }
      Widget scroll(bool badge) => LayoutBuilder(
            builder: (context, box) => SingleChildScrollView(
              child: ConstrainedBox(
                constraints: BoxConstraints(minHeight: box.maxHeight),
                child: IntrinsicHeight(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: children(const Spacer(), badge: badge),
                  ),
                ),
              ),
            ),
          );
      if (widget.poweredBy == null) return scroll(true);
      // The badge stays at the foot of the column, in view at the window's
      // first size; the rest scrolls above it.
      return Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Expanded(child: scroll(false)),
          widget.poweredBy!,
          const SizedBox(height: 2),
        ],
      );
    });
  }
}

/// The mark, the sentence and an optional link of the home status.
class HomeStatusLine extends StatelessWidget {
  const HomeStatusLine({super.key, required this.status});
  final HomeStatus status;

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    return Row(
      crossAxisAlignment: CrossAxisAlignment.center,
      children: [
        NdStatusMark(kind: status.kind),
        const SizedBox(width: 10),
        Flexible(
          child: Wrap(
            crossAxisAlignment: WrapCrossAlignment.center,
            spacing: 6,
            children: [
              Text(status.text, style: t.body),
              if (status.linkLabel != null)
                NdButton.link(label: status.linkLabel!, onPressed: status.onLink),
            ],
          ),
        ),
      ],
    );
  }
}

class _ContactRow extends StatelessWidget {
  const _ContactRow(
      {required this.icon, required this.text, this.link = false, this.onTap});
  final IconData icon;
  final String text;
  final bool link;
  final VoidCallback? onTap;

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 4),
      child: Row(children: [
        Icon(icon, size: 18, color: c.textMuted),
        const SizedBox(width: 14),
        Flexible(
          child: link
              ? NdButton.link(label: text, onPressed: onTap)
              : Text(text, style: t.body.copyWith(fontSize: 15)),
        ),
      ]),
    );
  }
}

/// The ways to connect besides a full session.
enum ConnectWay { files, camera, terminal, tunnel }

/// The name of [way], the same in More ways to connect and in a computer's
/// row menu. The terminal is still in beta and says so in both.
String connectWayLabel(ConnectWay way) => switch (way) {
      ConnectWay.files => tr('nd-home-files-only'),
      ConnectWay.camera => tr('nd-home-camera'),
      ConnectWay.terminal => tr('nd-beta', [tr('nd-home-terminal')]),
      ConnectWay.tunnel => tr('nd-home-tunnel'),
    };

/// The name of the row menu's terminal as administrator, worded like the
/// terminal next to it.
String terminalAsAdminLabel() => tr('nd-beta', [tr('nd-home-terminal-admin')]);

/// The top of the right column: title, the ID field with Connect, the hint
/// and More ways to connect.
class ConnectHeader extends StatelessWidget {
  const ConnectHeader({
    super.key,
    required this.field,
    required this.onConnect,
    required this.moreWays,
    this.approvalWays = const [],
    this.error,
  });

  /// The ID field (an autocomplete field in the app).
  final Widget field;
  final VoidCallback? onConnect;

  /// (label, action) of More ways to connect.
  final List<(String, VoidCallback)> moreWays;

  /// (label, action) of Request approval below them.
  final List<(String, VoidCallback)> approvalWays;

  /// Shown in place of the hint, such as when Connect is pressed without an
  /// ID.
  final String? error;

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(tr('nd-home-connect-title'), style: t.title),
        const SizedBox(height: 20),
        Text(tr('nd-home-connect-field'), style: t.label),
        const SizedBox(height: 6),
        Row(children: [
          Expanded(child: field),
          const SizedBox(width: 8),
          NdButton.primary(
              label: translate('Connect'),
              size: NdButtonSize.lg,
              onPressed: onConnect),
        ]),
        const SizedBox(height: 8),
        Row(
          crossAxisAlignment: CrossAxisAlignment.center,
          children: [
            Expanded(
              child: error == null
                  ? Text(tr('nd-home-connect-hint'), style: t.small)
                  : Row(children: [
                      Icon(NdIcons.error, size: 16, color: c.danger),
                      const SizedBox(width: 6),
                      Flexible(
                          child: Text(error!,
                              style: t.small.copyWith(color: c.danger))),
                    ]),
            ),
            MenuAnchor(
              style: ndMenuStyle(context),
              alignmentOffset: const Offset(0, 4),
              menuChildren: [
                for (final m in moreWays)
                  NdMenuItem(label: m.$1, onPressed: m.$2),
                if (approvalWays.isNotEmpty) ...[
                  const NdMenuDivider(),
                  NdSubmenu(
                    label: translate('Request approval'),
                    children: [
                      for (final m in approvalWays)
                        NdMenuItem(label: m.$1, onPressed: m.$2),
                    ],
                  ),
                ],
              ],
              builder: (context, controller, _) => NdButton(
                label: tr('nd-home-more-ways'),
                kind: NdButtonKind.ghost,
                size: NdButtonSize.sm,
                trailingIcon: NdIcons.expandMore,
                onPressed: () =>
                    controller.isOpen ? controller.close() : controller.open(),
              ),
            ),
          ],
        ),
      ],
    );
  }
}

/// One computer in the list: name and ID, system, status, Connect on hover
/// and the row menu.
class NdPeerRow extends StatefulWidget {
  const NdPeerRow({
    super.key,
    required this.name,
    required this.id,
    required this.platform,
    required this.online,
    this.favourite = false,
    this.note,
    this.lastSeen,
    this.showStatus = true,
    this.selected = false,
    this.onConnect,
    this.onTap,
    this.onMenu,
    this.forceHover = false,
    this.leading,
  });

  final String name;
  final String id;
  final String platform;
  final bool online;
  final bool favourite;
  final String? note;
  final String? lastSeen;

  /// False while the server is not reachable: the status column is empty
  /// and Connect is hidden.
  final bool showStatus;
  final bool selected;
  final VoidCallback? onConnect;
  final VoidCallback? onTap;

  /// Opens the row menu at the given global position.
  final void Function(Offset globalPosition)? onMenu;
  final bool forceHover;

  /// A checkbox in multi-selection mode.
  final Widget? leading;

  @override
  State<NdPeerRow> createState() => _NdPeerRowState();
}

class _NdPeerRowState extends State<NdPeerRow> {
  bool _hover = false;
  // Focus on the row or on its Connect or menu button.
  bool _focusWithin = false;
  final _rowKey = GlobalKey();

  void _openMenuAtRow() {
    final box = _rowKey.currentContext?.findRenderObject() as RenderBox?;
    if (box == null || widget.onMenu == null) return;
    widget.onMenu!(box.localToGlobal(box.size.center(Offset.zero)));
  }

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    final hover = _hover || widget.forceHover || _focusWithin;
    final os = ndOsFromPlatform(widget.platform);
    // One name for the row: what the eye reads across it.
    final rowLabel = [
      widget.name,
      formatNdId(widget.id),
      if ((widget.note ?? '').isNotEmpty) widget.note!,
      if (widget.platform.isNotEmpty) widget.platform,
      if (widget.showStatus) widget.online ? tr('nd-online') : tr('nd-offline'),
      if (widget.lastSeen != null) widget.lastSeen!,
    ].join(', ');
    // Enter connects, Shift+F10 or the menu key opens the row menu.
    return Focus(
      canRequestFocus: false,
      skipTraversal: true,
      includeSemantics: false,
      onFocusChange: (f) => setState(() => _focusWithin = f),
      child: NdPressable(
        key: _rowKey,
        label: rowLabel,
        keepChildSemantics: true,
        selected: widget.selected,
        ringOutset: 0,
        onHover: (v) => setState(() => _hover = v),
        onPressed: widget.onConnect ?? widget.onTap,
        onDoubleTap: widget.onConnect,
        onSecondaryTapUp: widget.onMenu == null
            ? null
            : (d) => widget.onMenu!(d.globalPosition),
        keys: widget.onMenu == null
            ? const {}
            : {
                const SingleActivator(LogicalKeyboardKey.f10, shift: true):
                    _openMenuAtRow,
                const SingleActivator(LogicalKeyboardKey.contextMenu):
                    _openMenuAtRow,
              },
        child: Container(
          constraints: const BoxConstraints(minHeight: 54),
          padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 6),
          decoration: BoxDecoration(
            color: hover || widget.selected ? c.hover : Colors.transparent,
            border: Border(bottom: BorderSide(color: c.rule)),
          ),
          child: LayoutBuilder(builder: (context, constraints) {
            final cols = NdPeerRowColumns.forWidth(constraints.maxWidth,
                lastSeen: widget.lastSeen != null,
                leading: widget.leading != null);
            return Row(children: [
            if (widget.leading != null) ...[
              widget.leading!,
              const SizedBox(width: 10),
            ],
            Expanded(
              child: ExcludeSemantics(
                child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                mainAxisSize: MainAxisSize.min,
                children: [
                  Row(mainAxisSize: MainAxisSize.min, children: [
                    Flexible(
                      child: Text(widget.name,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: t.label.copyWith(fontWeight: FontWeight.w600)),
                    ),
                    if (widget.favourite) ...[
                      const SizedBox(width: 4),
                      Icon(NdIcons.starFilled, size: 16, color: c.textMuted),
                    ],
                  ]),
                  const SizedBox(height: 2),
                  Text(
                    [
                      formatNdId(widget.id),
                      if ((widget.note ?? '').isNotEmpty) widget.note!,
                    ].join('   '),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: t.mono.copyWith(color: c.textMuted),
                  ),
                ],
              ),
              ),
            ),
            const SizedBox(width: 8),
            ExcludeSemantics(
              child: Row(mainAxisSize: MainAxisSize.min, children: [
            SizedBox(
              width: cols.platformText
                  ? NdPeerRowColumns.platformWidth
                  : NdPeerRowColumns.markWidth,
              child: Row(children: [
                NdOsMark(os: os),
                if (cols.platformText) ...[
                  const SizedBox(width: 10),
                  Flexible(
                    child: Text(widget.platform,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: t.body),
                  ),
                ],
              ]),
            ),
            if (widget.lastSeen != null && cols.lastSeen)
              SizedBox(
                width: 98,
                child: Text(widget.lastSeen!,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: t.body.copyWith(color: c.textMuted)),
              ),
            if (cols.status)
            SizedBox(
              width: NdPeerRowColumns.statusWidth,
              child: widget.showStatus
                  ? NdStatus(
                      kind: widget.online
                          ? NdStatusKind.good
                          : NdStatusKind.offline,
                      text: widget.online
                          ? tr('nd-online')
                          : tr('nd-offline'))
                  : const SizedBox.shrink(),
            ),
              ]),
            ),
            SizedBox(
              width: 76,
              child: hover && widget.showStatus && widget.onConnect != null
                  ? Align(
                      alignment: Alignment.centerRight,
                      child: NdButton(
                          label: translate('Connect'),
                          size: NdButtonSize.sm,
                          onPressed: widget.onConnect),
                    )
                  : null,
            ),
            const SizedBox(width: 6),
            Builder(
              builder: (bctx) => NdIconButton(
                icon: NdIcons.moreVert,
                tooltip: tr('nd-row-menu'),
                color: c.text,
                onPressed: widget.onMenu == null
                    ? null
                    : () {
                        final box = bctx.findRenderObject() as RenderBox;
                        widget.onMenu!(
                            box.localToGlobal(box.size.center(Offset.zero)));
                      },
              ),
            ),
          ]);
          }),
        ),
      ),
    );
  }
}

/// Which columns of an [NdPeerRow] fit next to the name. The name and ID
/// keep at least [nameMin]; on a narrower row the last seen time goes
/// first, then the system's name (its mark stays), then the status.
class NdPeerRowColumns {
  const NdPeerRowColumns(
      {this.lastSeen = true, this.platformText = true, this.status = true});

  final bool lastSeen;
  final bool platformText;
  final bool status;

  static const double nameMin = 110;
  static const double platformWidth = 126;
  static const double markWidth = 28;
  static const double lastSeenWidth = 98;
  static const double statusWidth = 76;

  /// The gap after the name, the Connect slot, the gap and the menu
  /// button. The width given is inside the row's padding.
  static const double _fixed = 8 + 76 + 6 + 30;

  static NdPeerRowColumns forWidth(double width,
      {required bool lastSeen, bool leading = false}) {
    final room = width - _fixed - (leading ? 34 : 0) - nameMin;
    final full = platformWidth + statusWidth + (lastSeen ? lastSeenWidth : 0);
    if (room >= full) return const NdPeerRowColumns();
    if (room >= platformWidth + statusWidth) {
      return const NdPeerRowColumns(lastSeen: false);
    }
    if (room >= markWidth + statusWidth) {
      return const NdPeerRowColumns(lastSeen: false, platformText: false);
    }
    return const NdPeerRowColumns(
        lastSeen: false, platformText: false, status: false);
  }
}

/// The list's header: text tabs, the search field and [actions].
class PeerListHeader<T> extends StatelessWidget {
  const PeerListHeader({
    super.key,
    required this.tabs,
    required this.value,
    required this.onChanged,
    required this.search,
    this.actions = const [],
  });

  final List<NdTab<T>> tabs;
  final T value;
  final ValueChanged<T> onChanged;
  final Widget search;
  final List<Widget> actions;

  @override
  Widget build(BuildContext context) {
    return NdTabs<T>(
      tabs: tabs,
      value: value,
      onChanged: onChanged,
      trailing: Row(mainAxisSize: MainAxisSize.min, children: [
        search,
        for (final a in actions) ...[const SizedBox(width: 4), a],
      ]),
    );
  }
}

/// A sentence in place of an empty list, muted as in the console, and a
/// second line ([hint]) that says what to do.
class PeerListEmpty extends StatelessWidget {
  const PeerListEmpty(
      {super.key, required this.text, this.hint, this.action});
  final String text;
  final String? hint;
  final Widget? action;

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    final style = t.body.copyWith(color: context.nd.textMuted);
    return Padding(
      padding: const EdgeInsets.only(top: 24),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          ConstrainedBox(
            constraints: const BoxConstraints(maxWidth: 480),
            child: Text(text, style: style),
          ),
          if (hint != null)
            ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 480),
              child: Text(hint!, style: style),
            ),
          if (action != null) ...[const SizedBox(height: 12), action!],
        ],
      ),
    );
  }
}

/// Puts [text] on the clipboard.
void ndCopy(String text) => Clipboard.setData(ClipboardData(text: text));

/// The ID to put into the pairing QR code, or '' while the ID field still
/// shows [placeholder]. The placeholder is a translated text, so it differs
/// per language.
String pairingDeviceId(String shown, String placeholder) {
  final id = shown.trim();
  return id == placeholder.trim() ? '' : id;
}

/// Scheme, host and port of the server address [input] the person typed
/// into the Companion's setup card ("https://support.example.com"), null
/// when it isn't an http or https address.
String? supportServerOrigin(String input) {
  Uri? parsed;
  try {
    parsed = Uri.parse(input.trim());
  } catch (_) {}
  if (parsed == null ||
      !parsed.hasAuthority ||
      parsed.host.isEmpty ||
      !{'http', 'https'}.contains(parsed.scheme.toLowerCase())) {
    return null;
  }
  return Uri(
    scheme: parsed.scheme.toLowerCase(),
    host: parsed.host,
    port: parsed.hasPort ? parsed.port : null,
  ).toString().replaceFirst(RegExp(r'/$'), '');
}

/// The ID server and relay address for the server at [origin]
/// ([supportServerOrigin]): its host. The port of the address is the
/// console's, so it stays out: the ID server and the relay listen on their
/// own ports of the same host.
String supportIdServer(String origin) {
  final host = Uri.parse(origin).host;
  return host.contains(':') ? '[$host]' : host;
}

/// The Companion's Home before it knows its server: the person enters the
/// server address their support team gave them. [message] is an error
/// under the field, empty for none.
class SupportSetupCard extends StatelessWidget {
  const SupportSetupCard({
    super.key,
    required this.controller,
    required this.busy,
    required this.message,
    required this.onConnect,
  });

  final TextEditingController controller;
  final bool busy;
  final String message;
  final VoidCallback onConnect;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Container(
      margin: const EdgeInsets.fromLTRB(12, 8, 12, 6),
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: theme.colorScheme.surface,
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: context.nd.rule),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(tr('nd-home-support-setup-title'),
              style: theme.textTheme.titleSmall),
          const SizedBox(height: 6),
          Text(
            tr('nd-home-support-setup-lead'),
            style: const TextStyle(fontSize: 11),
          ),
          const SizedBox(height: 8),
          TextField(
            controller: controller,
            keyboardType: TextInputType.url,
            decoration: InputDecoration(
              labelText: tr('nd-home-support-setup-field'),
              // An example address, the same in every language.
              hintText: 'https://support.example.com',
              isDense: true,
            ),
          ),
          const SizedBox(height: 8),
          SizedBox(
            width: double.infinity,
            child: ElevatedButton(
              onPressed: busy ? null : onConnect,
              child: busy
                  ? const SizedBox(
                      width: 16,
                      height: 16,
                      child: CircularProgressIndicator(strokeWidth: 2),
                    )
                  : Text(translate('Connect')),
            ),
          ),
          if (message.isNotEmpty) ...[
            const SizedBox(height: 6),
            Text(message,
                style: TextStyle(
                  fontSize: 11,
                  color: theme.colorScheme.error,
                )),
          ],
        ],
      ),
    );
  }
}

/// Whether the server has this computer as an added device, from the
/// option neodesk-device-standing ([standing]): its last enrollment answer
/// approved the computer's ID [deviceId] while the API server was
/// [apiServer], and nothing it said since (waiting for approval, removed,
/// blocked, its key not taken) takes that back. A computer moved to another
/// server has another API server, so it is not added there. An app that
/// never heard an approval (an older server, a first start) has none in
/// the option, so the code to add it shows.
bool serverHasComputer(String standing,
    {required String deviceId, required String apiServer}) {
  Map<String, dynamic> said = const {};
  try {
    final value = jsonDecode(standing);
    if (value is Map<String, dynamic>) said = value;
  } catch (_) {}
  final id = deviceId.replaceAll(RegExp(r'\s'), '');
  String text(String key) => (said[key] as String? ?? '').trim();
  return id.isNotEmpty &&
      text('added_id') == id &&
      apiServer.trim().isNotEmpty &&
      text('added_server') == apiServer.trim() &&
      said['banned'] != true &&
      text('enrollment').isEmpty &&
      text('signal').isEmpty;
}

/// The Companion's pairing code on Home: the card [card] while the server
/// doesn't have this computer ([added] false). Once it has, a link shows
/// the code again on purpose (to move the computer to another folder or
/// organization), and a second one hides it.
class PairingSection extends StatelessWidget {
  const PairingSection({
    super.key,
    required this.added,
    required this.shown,
    required this.card,
    required this.onShow,
    required this.onHide,
  });

  final bool added;
  final bool shown;
  final Widget card;
  final VoidCallback onShow;
  final VoidCallback onHide;

  @override
  Widget build(BuildContext context) {
    if (!added) return card;
    if (shown) {
      return Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          card,
          NdButton.link(label: tr('nd-home-pairing-hide'), onPressed: onHide),
        ],
      );
    }
    return Padding(
      padding: const EdgeInsets.fromLTRB(12, 4, 12, 2),
      child: Center(
        child: NdButton.link(
            label: tr('nd-home-pairing-show'), onPressed: onShow),
      ),
    );
  }
}

/// The Companion's pairing QR code [code] with its heading and the
/// computer's ID under it: the support team adds this computer in the
/// console with the code.
class PairingQrCard extends StatelessWidget {
  const PairingQrCard({super.key, required this.code, required this.deviceId});

  final Widget code;
  final String deviceId;

  @override
  Widget build(BuildContext context) {
    return Container(
      margin: const EdgeInsets.fromLTRB(12, 8, 12, 6),
      padding: const EdgeInsets.all(10),
      decoration: BoxDecoration(
        color: Theme.of(context).colorScheme.surface,
        borderRadius: BorderRadius.circular(10),
      ),
      child: Column(
        children: [
          Text(tr('nd-home-pairing-title'),
              textAlign: TextAlign.center,
              style:
                  const TextStyle(fontSize: 12, fontWeight: FontWeight.w600)),
          const SizedBox(height: 8),
          code,
          const SizedBox(height: 4),
          Text(deviceId,
              textAlign: TextAlign.center,
              style: const TextStyle(fontSize: 10)),
        ],
      ),
    );
  }
}

/// The notice that the server ended the app's sign-in above the computer
/// lists, for an app without Home's left column (outgoing only), where it
/// shows otherwise. Nothing while [show] is false or the sign-in didn't end.
class ConnectSignedOutNotice extends StatelessWidget {
  const ConnectSignedOutNotice(
      {super.key,
      required this.show,
      required this.signOut,
      required this.onSignIn});

  final bool show;
  final ServerSignOut signOut;
  final VoidCallback onSignIn;

  @override
  Widget build(BuildContext context) {
    if (!show) return const SizedBox.shrink();
    return Obx(() => signOut.ended.value
        ? Padding(
            padding: const EdgeInsets.only(top: 16),
            child: SignedOutNotice(onSignIn: onSignIn, onClose: signOut.clear),
          )
        : const SizedBox.shrink());
  }
}

/// Home's notice that the server ended the app's sign-in, with Sign in and
/// a close button.
class SignedOutNotice extends StatelessWidget {
  const SignedOutNotice(
      {super.key, required this.onSignIn, required this.onClose});

  final VoidCallback onSignIn;
  final VoidCallback onClose;

  @override
  Widget build(BuildContext context) {
    return NdNotice(
      tone: NdTone.warning,
      text: tr('nd-home-signed-out'),
      action: Row(mainAxisSize: MainAxisSize.min, children: [
        NdButton(
            label: tr('nd-sign-in'),
            size: NdButtonSize.sm,
            onPressed: onSignIn),
        const SizedBox(width: 4),
        NdIconButton(
            icon: NdIcons.close, tooltip: translate('Close'), onPressed: onClose),
      ]),
    );
  }
}
