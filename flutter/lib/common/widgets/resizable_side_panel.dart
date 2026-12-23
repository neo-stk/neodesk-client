import 'dart:math' as math;

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/theme/nd_theme.dart';
import 'package:flutter_hbb/models/platform_model.dart';

class ResizableSidePanel extends StatefulWidget {
  const ResizableSidePanel({
    super.key,
    required this.optionKey,
    required this.defaultWidth,
    required this.panel,
    required this.content,
    this.panelVisible = true,
  });

  static const minWidthForOneCard = _ResizableSidePanelState._minWidth +
      _ResizableSidePanelState._dividerWidth +
      _ResizableSidePanelState._peerCardSpace;

  final String optionKey;
  final double defaultWidth;
  final Widget panel;
  final Widget content;
  final bool panelVisible;

  @override
  State<ResizableSidePanel> createState() => _ResizableSidePanelState();
}

class _ResizableSidePanelState extends State<ResizableSidePanel> {
  static const _minWidth = 150.0;
  static const _maxWidth = 300.0;
  static const _dividerWidth = 12.0;
  static const _minContentWidth = 120.0;
  // One 220 px peer card plus its 12 px spacing.
  static const _peerCardSpace = 232.0;
  late double _width;
  bool _hovering = false;

  @override
  void initState() {
    super.initState();
    final saved =
        double.tryParse(bind.mainGetLocalOption(key: widget.optionKey));
    _width = (saved != null && saved.isFinite ? saved : widget.defaultWidth)
        .clamp(_minWidth, _maxWidth)
        .toDouble();
  }

  void _saveWidth() {
    bind.mainSetLocalOption(
        key: widget.optionKey, value: _width.round().toString());
  }

  @override
  Widget build(BuildContext context) => LayoutBuilder(
        builder: (context, constraints) {
          final room = constraints.maxWidth - _dividerWidth;
          final maxWidth = math
              .max(room - _peerCardSpace,
                  math.min(_minWidth, room - _minContentWidth))
              .clamp(0, _maxWidth)
              .toDouble();
          final visibleWidth = math.min(_width, maxWidth);
          final direction = Directionality.of(context);
          final sign = direction == TextDirection.rtl ? -1 : 1;
          return Row(
            children: [
              Offstage(
                offstage: !widget.panelVisible,
                child: SizedBox(width: visibleWidth, child: widget.panel),
              ),
              if (widget.panelVisible && maxWidth >= _minWidth)
                MouseRegion(
                  cursor: SystemMouseCursors.resizeLeftRight,
                  onEnter: (_) => setState(() => _hovering = true),
                  onExit: (_) => setState(() => _hovering = false),
                  child: GestureDetector(
                    behavior: HitTestBehavior.opaque,
                    onHorizontalDragUpdate: (details) {
                      final width =
                          math.min(_width, maxWidth) + sign * details.delta.dx;
                      setState(() =>
                          _width = width.clamp(_minWidth, maxWidth).toDouble());
                    },
                    onHorizontalDragEnd: (_) => _saveWidth(),
                    onHorizontalDragCancel: _saveWidth,
                    child: SizedBox(
                      width: _dividerWidth,
                      height: double.infinity,
                      child: Center(
                        child: Container(
                          width: 2,
                          height: 24,
                          decoration: BoxDecoration(
                            borderRadius: BorderRadius.circular(1),
                            color:
                                _hovering ? context.nd.accent : context.nd.rule,
                          ),
                        ),
                      ),
                    ),
                  ),
                ),
              Expanded(child: widget.content),
            ],
          );
        },
      );
}
