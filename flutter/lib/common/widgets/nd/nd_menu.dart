import 'package:flutter/material.dart';

import '../../theme/nd_theme.dart';
import 'nd_icons.dart';

/// The Menu component: bgFloat, 1 px rule border, shadow, 32 px items with
/// an 18 px leading column for checks and radio marks.
MenuStyle ndMenuStyle(BuildContext context, {double? minWidth}) {
  final c = context.nd;
  return MenuStyle(
    backgroundColor: WidgetStatePropertyAll(c.bgFloat),
    surfaceTintColor: const WidgetStatePropertyAll(Colors.transparent),
    shadowColor: WidgetStatePropertyAll(c.shadowFar),
    elevation: const WidgetStatePropertyAll(8),
    padding:
        const WidgetStatePropertyAll(EdgeInsets.symmetric(vertical: 4)),
    minimumSize: WidgetStatePropertyAll(Size(minWidth ?? 240, 0)),
    shape: WidgetStatePropertyAll(RoundedRectangleBorder(
        borderRadius: NdSize.r, side: BorderSide(color: c.rule))),
  );
}

ButtonStyle ndMenuItemStyle(BuildContext context, {bool danger = false}) {
  final c = context.nd;
  final t = context.ndText;
  return ButtonStyle(
    minimumSize: const WidgetStatePropertyAll(Size(0, 32)),
    maximumSize: const WidgetStatePropertyAll(Size(double.infinity, 32)),
    padding: const WidgetStatePropertyAll(
        EdgeInsets.only(left: 10, right: 12)),
    textStyle: WidgetStatePropertyAll(t.body),
    foregroundColor: WidgetStateProperty.resolveWith((s) {
      if (s.contains(WidgetState.disabled)) return c.textMuted;
      return danger ? c.danger : c.text;
    }),
    iconColor: WidgetStatePropertyAll(c.textMuted),
    iconSize: const WidgetStatePropertyAll(18),
    backgroundColor: WidgetStateProperty.resolveWith((s) =>
        (s.contains(WidgetState.hovered) ||
                    s.contains(WidgetState.focused)) &&
                !s.contains(WidgetState.disabled)
            ? c.hover
            : Colors.transparent),
    overlayColor: const WidgetStatePropertyAll(Colors.transparent),
    shape: const WidgetStatePropertyAll(RoundedRectangleBorder()),
    // Keyboard focus: a 2 px accent outline; the hover fill alone is under
    // 3:1 against the menu.
    side: WidgetStateProperty.resolveWith((s) => s.contains(WidgetState.focused)
        ? BorderSide(color: c.accent, width: 2)
        : null),
    splashFactory: NoSplash.splashFactory,
  );
}

enum NdMenuLead { none, check }

class _Lead extends StatelessWidget {
  const _Lead(this.lead);
  final NdMenuLead lead;

  @override
  Widget build(BuildContext context) => SizedBox(
      width: 18,
      height: 18,
      child: lead == NdMenuLead.check
          ? Center(
              child: Icon(NdIcons.check, size: 18, color: context.nd.accent))
          : null);
}

/// One menu entry.
class NdMenuItem extends StatelessWidget {
  const NdMenuItem({
    super.key,
    required this.label,
    required this.onPressed,
    this.leading = NdMenuLead.none,
    this.danger = false,
    this.prefix,
    this.focusNode,
  });

  final String label;
  final VoidCallback? onPressed;
  final NdMenuLead leading;
  final bool danger;

  /// Shown between the lead column and the label, such as a language's flag.
  final Widget? prefix;
  final FocusNode? focusNode;

  @override
  Widget build(BuildContext context) {
    final item = MenuItemButton(
      focusNode: focusNode,
      onPressed: onPressed,
      style: ndMenuItemStyle(context, danger: danger),
      leadingIcon: _Lead(leading),
      child: prefix == null
          ? Text(label)
          : Row(mainAxisSize: MainAxisSize.min, children: [
              prefix!,
              const SizedBox(width: 8),
              Text(label),
            ]),
    );
    if (leading != NdMenuLead.check) return item;
    // The check is drawn; say it too.
    return MergeSemantics(child: Semantics(checked: true, child: item));
  }
}

/// The style of an item that opens a submenu. Flutter's SubmenuButton
/// draws a Material arrow (24 px, in the icon colour) at the end of every
/// such item; this style makes that arrow transparent, and NdSubmenuMark
/// draws NdIcons.chevronRight in its place.
ButtonStyle ndSubmenuItemStyle(BuildContext context) =>
    ndMenuItemStyle(context).copyWith(
        iconColor: const WidgetStatePropertyAll(Colors.transparent));

/// [child], a SubmenuButton with ndSubmenuItemStyle, with the chevron drawn
/// where Flutter's arrow is: 24 px wide, before the item's 12 px end padding.
class NdSubmenuMark extends StatelessWidget {
  const NdSubmenuMark({super.key, required this.child});
  final Widget child;

  @override
  Widget build(BuildContext context) {
    return Stack(fit: StackFit.passthrough, children: [
      child,
      Positioned(
        top: 0,
        bottom: 0,
        right: 12 + (24 - 18) / 2,
        child: IgnorePointer(
          child: Center(
            child: Icon(NdIcons.chevronRight,
                size: 18, color: context.nd.textMuted),
          ),
        ),
      ),
    ]);
  }
}

/// A menu entry that opens a submenu to the side.
class NdSubmenu extends StatelessWidget {
  const NdSubmenu({
    super.key,
    required this.label,
    required this.children,
  });

  final String label;
  final List<Widget> children;

  @override
  Widget build(BuildContext context) {
    return NdSubmenuMark(
      child: SubmenuButton(
        style: ndSubmenuItemStyle(context),
        menuStyle: ndMenuStyle(context),
        leadingIcon: const _Lead(NdMenuLead.none),
        menuChildren: children,
        child: Text(label),
      ),
    );
  }
}

class NdMenuDivider extends StatelessWidget {
  const NdMenuDivider({super.key});

  @override
  Widget build(BuildContext context) => Container(
        height: 1,
        margin: const EdgeInsets.symmetric(vertical: 4),
        color: context.nd.rule,
      );
}
