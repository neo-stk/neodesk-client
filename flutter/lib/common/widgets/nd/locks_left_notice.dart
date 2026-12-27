// The install of the service left the password and other locked settings of
// this person's profile behind, or took their proxy over. The service writes the
// options (src/ipc.rs OPTION_LOCKS_LEFT and OPTION_PROXY_NOTE); the notice stays
// until somebody closes it.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';

/// The option the service writes when something stayed behind.
const kOptionNdLocksLeft = 'nd-locks-left';

/// The option it writes for the proxy: "left", or the host and port of one that
/// came over.
const kOptionNdInstallProxy = 'nd-install-proxy';

/// The language key of the notice for the option's value; null without one.
/// "2fa" names two-factor authentication too.
String? locksLeftKey(String value) => switch (value) {
      '' => null,
      '2fa' => 'nd-install-locks-2fa-left',
      _ => 'nd-install-locks-left',
    };

/// The text of the notice for the values of the two options; null without one.
String? locksLeftText(
    String locks, String proxy, String Function(String) translate) {
  final key = locksLeftKey(locks);
  final said = [
    if (key != null) translate(key),
    if (proxy == 'left')
      translate('nd-install-proxy-left')
    else if (proxy.isNotEmpty)
      translate('nd-install-proxy-taken').replaceFirst('{}', proxy),
  ];
  return said.isEmpty ? null : said.join(' ');
}

class LocksLeftNotice extends StatefulWidget {
  const LocksLeftNotice({
    super.key,
    required this.read,
    required this.readProxy,
    required this.onClose,
    required this.translate,
    this.poll = const Duration(seconds: 5),
    this.padding = EdgeInsets.zero,
  });

  /// Reads the value of [kOptionNdLocksLeft].
  final String Function() read;

  /// Reads the value of [kOptionNdInstallProxy].
  final String Function() readProxy;

  /// Clears both.
  final Future<void> Function() onClose;
  final String Function(String) translate;

  /// How often the notice reads the options again.
  final Duration poll;
  final EdgeInsets padding;

  @override
  State<LocksLeftNotice> createState() => _LocksLeftNoticeState();
}

class _LocksLeftNoticeState extends State<LocksLeftNotice> {
  late (String, String) _value = _values();
  late final Timer _timer;

  (String, String) _values() => (widget.read(), widget.readProxy());

  void _read() {
    final value = _values();
    if (value != _value && mounted) setState(() => _value = value);
  }

  @override
  void initState() {
    super.initState();
    _timer = Timer.periodic(widget.poll, (_) => _read());
  }

  @override
  void dispose() {
    _timer.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final text = locksLeftText(_value.$1, _value.$2, widget.translate);
    if (text == null) return const SizedBox.shrink();
    return Padding(
      padding: widget.padding,
      child: NdNotice(
        tone: NdTone.warning,
        text: text,
        action: NdIconButton(
          icon: NdIcons.close,
          tooltip: widget.translate('Close'),
          onPressed: () async {
            await widget.onClose();
            _read();
          },
        ),
      ),
    );
  }
}
