// The note "Isolated by your IT" while the device's IT keeps this computer
// isolated from the network (src/response/mod.rs). The service's process
// writes the option nd-isolation-note with the sender's name and the end
// time; the windows show the note as long as it is set.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/nd_format.dart';
import 'package:flutter_hbb/common/nd_json.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';

/// The option the service's process writes (response/mod.rs NOTE_OPTION).
const kOptionNdIsolationNote = 'nd-isolation-note';

/// The note's text for the option's value `raw`; null while nothing is
/// isolated. `tr` translates a language key.
String? isolationNoteText(String raw, String Function(String) tr) {
  if (raw.trim().isEmpty) return null;
  final note = jsonObject(raw);
  final name = (note['it_name'] is String ? note['it_name'] as String : '').trim();
  var text = name.isEmpty
      ? tr('nd-response-isolated')
      : tr('nd-response-isolated-name').replaceFirst('{}', name);
  final until = DateTime.tryParse(note['until'] is String ? note['until'] as String : '');
  if (until != null) {
    text += ' ${tr('nd-response-isolated-until').replaceFirst('{}', NdFormat.dateTime(until.toLocal()))}';
  }
  return text;
}

class IsolationNotice extends StatefulWidget {
  const IsolationNotice({
    super.key,
    required this.read,
    required this.translate,
    this.poll = const Duration(seconds: 5),
    this.padding = const EdgeInsets.fromLTRB(16, 12, 16, 0),
  });

  /// Reads the option's value.
  final String Function() read;
  final String Function(String) translate;

  /// How often the notice reads the option again.
  final Duration poll;

  /// Space around the notice: the Companion's pages need it, the home
  /// window's list of notices spaces them itself.
  final EdgeInsets padding;

  @override
  State<IsolationNotice> createState() => _IsolationNoticeState();
}

class _IsolationNoticeState extends State<IsolationNotice> {
  late String _raw = widget.read();
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    _timer = Timer.periodic(widget.poll, (_) {
      final raw = widget.read();
      if (raw != _raw && mounted) setState(() => _raw = raw);
    });
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final text = isolationNoteText(_raw, widget.translate);
    if (text == null) return const SizedBox.shrink();
    return Padding(
      padding: widget.padding,
      child: NdNotice(tone: NdTone.warning, text: text),
    );
  }
}
