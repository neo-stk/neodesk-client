import 'package:flutter/foundation.dart'
    show defaultTargetPlatform, TargetPlatform;
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/consts.dart' show kCommConfKeyLang;
import 'package:flutter_hbb/models/platform_model.dart' show bind, localeName;

import '../../theme/nd_theme.dart';
import 'nd_pressable.dart';
import 'nd_misc.dart';

/// translate() with {} placeholders filled from [args] in order.
String tr(String key, [List<Object?> args = const []]) {
  var s = translate(key);
  for (final a in args) {
    s = s.replaceFirst('{}', '${a ?? ''}');
  }
  return s;
}

/// A page of the NeoDesk docs at neode.sk, in German when the app speaks German.
String ndDocsUrl(String path) {
  var lang = bind.mainGetLocalOption(key: kCommConfKeyLang);
  if (lang.isEmpty || lang == 'default') lang = localeName;
  final prefix = lang.toLowerCase().startsWith('de') ? '/de' : '';
  return 'https://docs.neode.sk$prefix/$path';
}

/// The window's three buttons (Windows layout, also used on Linux when the
/// window manager draws none). 46 x 40, close hovers red.
class NdWindowControls extends StatelessWidget {
  const NdWindowControls({
    super.key,
    this.onMinimize,
    this.onMaximize,
    this.onClose,
    this.maximized = false,
    this.height = 40,
  });

  final VoidCallback? onMinimize;
  final VoidCallback? onMaximize;
  final VoidCallback? onClose;
  final bool maximized;
  final double height;

  @override
  Widget build(BuildContext context) {
    return Row(mainAxisSize: MainAxisSize.min, children: [
      if (onMinimize != null)
        NdWinButton(
            glyph: NdWinGlyph.minimize,
            tooltip: translate('Minimize'),
            onTap: onMinimize,
            height: height),
      if (onMaximize != null)
        NdWinButton(
            glyph: maximized ? NdWinGlyph.restore : NdWinGlyph.maximize,
            tooltip: translate(maximized ? 'Restore' : 'Maximize'),
            onTap: onMaximize,
            height: height),
      if (onClose != null)
        NdWinButton(
            glyph: NdWinGlyph.close,
            tooltip: translate('Close'),
            onTap: onClose,
            height: height,
            isClose: true),
    ]);
  }
}

enum NdWinGlyph { minimize, maximize, restore, close }

/// The window buttons' glyphs: 10 px with a 1 px line, as Windows draws
/// its own, so the four have the same size and weight. Icon fonts draw a
/// short heavy dash, a large thin square and a mid-size cross.
class NdWinGlyphPainter extends CustomPainter {
  const NdWinGlyphPainter(this.glyph, this.color);
  final NdWinGlyph glyph;
  final Color color;

  static const double size = 10;

  @override
  void paint(Canvas canvas, Size size) {
    final p = Paint()
      ..color = color
      ..style = PaintingStyle.stroke
      ..strokeWidth = 1;
    // Straight lines sit on half pixels so they cover whole pixels.
    switch (glyph) {
      case NdWinGlyph.minimize:
        canvas.drawLine(const Offset(0, 4.5), const Offset(10, 4.5), p);
      case NdWinGlyph.maximize:
        canvas.drawRect(const Rect.fromLTRB(0.5, 0.5, 9.5, 9.5), p);
      case NdWinGlyph.restore:
        canvas.drawRect(const Rect.fromLTRB(0.5, 2.5, 7.5, 9.5), p);
        canvas.drawPath(
            Path()
              ..moveTo(2.5, 2.5)
              ..lineTo(2.5, 0.5)
              ..lineTo(9.5, 0.5)
              ..lineTo(9.5, 7.5)
              ..lineTo(7.5, 7.5),
            p);
      case NdWinGlyph.close:
        p.isAntiAlias = true;
        canvas.drawLine(Offset.zero, const Offset(10, 10), p);
        canvas.drawLine(const Offset(10, 0), const Offset(0, 10), p);
    }
  }

  @override
  bool shouldRepaint(NdWinGlyphPainter oldDelegate) =>
      oldDelegate.glyph != glyph || oldDelegate.color != color;
}

/// One window button, 46 x [height]; the close button hovers red.
class NdWinButton extends StatefulWidget {
  const NdWinButton({
    super.key,
    required this.glyph,
    required this.tooltip,
    required this.onTap,
    required this.height,
    this.isClose = false,
  });

  final NdWinGlyph glyph;
  final String tooltip;
  final VoidCallback? onTap;
  final double height;
  final bool isClose;

  @override
  State<NdWinButton> createState() => _WinButtonState();
}

class _WinButtonState extends State<NdWinButton> {
  bool _hover = false;

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final bg = _hover
        ? (widget.isClose ? c.windowCloseHover : c.hover)
        : Colors.transparent;
    final fg = widget.onTap == null
        ? c.textMuted
        : (_hover && widget.isClose ? c.onWindowCloseHover : c.text);
    return NdPressable(
      label: widget.tooltip,
      ringOutset: 0,
      onHover: (v) => setState(() => _hover = v),
      onPressed: widget.onTap,
      child: Tooltip(
        message: widget.tooltip,
        excludeFromSemantics: true,
        waitDuration: const Duration(seconds: 1),
        child: Container(
          width: 46,
          height: widget.height,
          color: bg,
          alignment: Alignment.center,
          child: CustomPaint(
            size: const Size.square(NdWinGlyphPainter.size),
            painter: NdWinGlyphPainter(widget.glyph, fg),
          ),
        ),
      ),
    );
  }
}

/// The free part of a custom title bar. All of it moves the window, also
/// where nothing is drawn (the gap between the brand and the buttons, and
/// above and below the brand: it takes the bar's full height), and takes
/// taps for a double click to maximise. Widgets inside it that handle taps
/// themselves (tabs) keep them. Needs a bar of bounded height.
class NdTitleDragArea extends StatelessWidget {
  const NdTitleDragArea({
    super.key,
    required this.onDragStart,
    this.onTap,
    this.onDragCancel,
    this.onDragEnd,
    required this.child,
  });

  final VoidCallback onDragStart;
  final VoidCallback? onTap;
  final VoidCallback? onDragCancel;
  final VoidCallback? onDragEnd;
  final Widget child;

  @override
  Widget build(BuildContext context) {
    return GestureDetector(
      behavior: HitTestBehavior.opaque,
      onTap: onTap,
      onPanStart: (_) => onDragStart(),
      onPanCancel: onDragCancel,
      onPanEnd: onDragEnd == null ? null : (_) => onDragEnd!(),
      child: SizedBox(height: double.infinity, child: child),
    );
  }
}

/// The room macOS takes at the start of a title bar for its close, minimize
/// and zoom buttons, as the main window's tab bar leaves it.
const double kNdMacWindowButtonsWidth = 78;

/// The 40 px title bar: brand at the start, window controls at the end. On
/// macOS the system draws its own window buttons at the start of the bar: the
/// brand starts after them and [controls] stay out.
class NdTitleBar extends StatelessWidget {
  const NdTitleBar({
    super.key,
    required this.brand,
    this.controls,
    this.height = 40,
  });

  final Widget brand;
  final Widget? controls;
  final double height;

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final mac = defaultTargetPlatform == TargetPlatform.macOS;
    return Container(
      height: height,
      decoration: BoxDecoration(
        color: c.titlebar,
        border: Border(bottom: BorderSide(color: c.rule)),
      ),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Padding(
            padding: EdgeInsets.only(
                left: mac ? kNdMacWindowButtonsWidth : 14, right: 12),
            child: Center(child: brand),
          ),
          const Spacer(),
          if (controls != null && !mac) controls!,
        ],
      ),
    );
  }
}

/// A text button in the title bar (Settings, Back).
class NdTitleBarText extends StatefulWidget {
  const NdTitleBarText(
      {super.key, required this.label, required this.onTap, this.icon});
  final String label;
  final VoidCallback onTap;
  final IconData? icon;

  @override
  State<NdTitleBarText> createState() => _NdTitleBarTextState();
}

class _NdTitleBarTextState extends State<NdTitleBarText> {
  bool _hover = false;

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    return Center(
      child: NdPressable(
        label: widget.label,
        onHover: (v) => setState(() => _hover = v),
        onPressed: widget.onTap,
        child: Container(
            constraints: const BoxConstraints(minHeight: 30),
            padding: const EdgeInsets.symmetric(horizontal: 10),
            alignment: Alignment.center,
            decoration: BoxDecoration(
              color: _hover ? c.hover : Colors.transparent,
              borderRadius: NdSize.r,
            ),
            child: Row(mainAxisSize: MainAxisSize.min, children: [
              if (widget.icon != null) ...[
                Icon(widget.icon, size: 16, color: c.text),
                const SizedBox(width: 6),
              ],
              Text(widget.label,
                  style: t.label.copyWith(fontSize: 13, height: 18 / 13)),
            ]),
          ),
      ),
    );
  }
}

/// The brand at the start of the title bar: the server's logo and name
/// when the branding has them (with the server's real host next to the
/// name when [serverHost] is given), otherwise the NeoDesk wordmark.
class NdTitleBrand extends StatelessWidget {
  const NdTitleBrand({
    super.key,
    this.serverLogo,
    this.serverName,
    this.serverHost,
    this.title,
  });

  final Widget? serverLogo;
  final String? serverName;

  /// The host of the server this app talks to, from its settings, never
  /// from the branding: shown muted next to [serverName].
  final String? serverHost;

  /// Small windows show their name after the mark (Quick Support).
  final String? title;

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    if (serverName != null && serverName!.isNotEmpty) {
      return Row(mainAxisSize: MainAxisSize.min, children: [
        if (serverLogo != null) ...[
          SizedBox(height: 18, width: 18, child: serverLogo),
          const SizedBox(width: 8),
        ],
        Flexible(
          child: Text(serverName!,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: t.label.copyWith(fontWeight: FontWeight.w600)),
        ),
        if ((serverHost ?? '').isNotEmpty) ...[
          const SizedBox(width: 10),
          Flexible(
            child: Text(serverHost!,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: t.small.copyWith(color: context.nd.textMuted)),
          ),
        ],
      ]);
    }
    if (title != null) {
      return Row(mainAxisSize: MainAxisSize.min, children: [
        const NdLogoMark(size: 18),
        const SizedBox(width: 8),
        Text(title!, style: t.label.copyWith(fontWeight: FontWeight.w500)),
      ]);
    }
    return const NdWordmark(height: 18);
  }
}

/// A window drawn by the app: title bar on top, page below on bg.
class NdWindowFrame extends StatelessWidget {
  const NdWindowFrame({super.key, required this.titleBar, required this.child});
  final Widget titleBar;
  final Widget child;

  @override
  Widget build(BuildContext context) {
    return ColoredBox(
      color: context.nd.bg,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [titleBar, Expanded(child: child)],
      ),
    );
  }
}
