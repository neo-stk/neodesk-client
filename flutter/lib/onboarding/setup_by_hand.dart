import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show ServerConfig, translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';

import 'docs_server.dart';

/// What the hand setup saves.
class HandSetup {
  const HandSetup({
    required this.idServer,
    required this.key,
    this.relayServer = '',
    this.apiServer = '',
  });

  final String idServer;
  final String key;
  final String relayServer;
  final String apiServer;
}

/// Errors per field after Save; null when the field is fine.
class HandSetupErrors {
  const HandSetupErrors({this.idServer, this.key, this.relayServer, this.apiServer});
  final String? idServer;
  final String? key;
  final String? relayServer;
  final String? apiServer;
  bool get isEmpty =>
      idServer == null && key == null && relayServer == null && apiServer == null;
}

const _addressFormKey = 'nd-address-form';

/// What to show for an address the core checked ([raw], the core's
/// mainTestIfValidServer answer): nothing when it's fine, the docs' example
/// server notice as it is, the form of an address for one the core found
/// malformed (its key, or the text of it), and for the system resolver's own words (in
/// English whatever the app's language) that the address wasn't found.
String? addressErrorText(String raw) {
  if (raw.isEmpty) return null;
  if (raw == tr(docsExampleServerKey)) return raw;
  final form = tr(_addressFormKey);
  if (raw == _addressFormKey || raw == form) return form;
  return tr('nd-hand-address-unknown');
}

/// The errors of Save from what setServerConfig left for the server, relay,
/// API and key fields ([raw], empty for none). Its server and relay errors
/// are the system resolver's words ("failed to lookup address information:
/// Name or service not known", "invalid port value"), in English whatever
/// the app's language; the dialog says in its own words that the address
/// wasn't found.
HandSetupErrors handSetupErrorsFrom(List<String> raw) {
  String? at(int i) => i < raw.length && raw[i].isNotEmpty ? raw[i] : null;
  String? address(int i) => addressErrorText(at(i) ?? '');

  return HandSetupErrors(
    idServer: address(0),
    relayServer: address(1),
    apiServer: at(2),
    key: at(3),
  );
}

/// Set up by hand: the server address and key from an administrator.
/// Replaces the old ID/Relay Server dialog.
class SetupByHandDialog extends StatefulWidget {
  const SetupByHandDialog({
    super.key,
    required this.initial,
    required this.onSave,
    required this.onCancel,
    this.locked = false,
  });

  final HandSetup initial;

  /// Checks and saves; returns the errors to show, or an empty set.
  final Future<HandSetupErrors> Function(HandSetup) onSave;
  final VoidCallback onCancel;

  /// Fields the server or a built-in option fixes.
  final bool locked;

  @override
  State<SetupByHandDialog> createState() => _SetupByHandDialogState();
}

class _SetupByHandDialogState extends State<SetupByHandDialog> {
  late final _id = TextEditingController(text: widget.initial.idServer);
  late final _key = TextEditingController(text: widget.initial.key);
  late final _relay = TextEditingController(text: widget.initial.relayServer);
  late final _api = TextEditingController(text: widget.initial.apiServer);
  late bool _more = widget.initial.relayServer.isNotEmpty ||
      widget.initial.apiServer.isNotEmpty;
  HandSetupErrors _errors = const HandSetupErrors();
  bool _busy = false;

  /// The plain HTTP address the person was warned about; the next Save
  /// saves it (L468).
  String? _insecure;

  /// Why the clipboard held no configuration, after Import.
  String? _pasteError;

  /// Fills the fields from a configuration string on the clipboard, as an
  /// admin copies it from another computer's Set up by hand or the server
  /// prints it. Save still checks and saves them.
  Future<void> _paste() async {
    final text = (await Clipboard.getData(Clipboard.kTextPlain))?.text?.trim();
    if (!mounted) return;
    if (text == null || text.isEmpty) {
      setState(() => _pasteError = translate('Clipboard is empty'));
      return;
    }
    ServerConfig? config;
    try {
      config = ServerConfig.decode(text);
    } catch (_) {}
    if (config == null || config.idServer.trim().isEmpty) {
      setState(() => _pasteError = translate('Invalid server configuration'));
      return;
    }
    setState(() {
      _id.text = config!.idServer.trim();
      _key.text = config.key.trim();
      _relay.text = config.relayServer.trim();
      _api.text = config.apiServer.trim();
      _more = _relay.text.isNotEmpty || _api.text.isNotEmpty;
      _errors = const HandSetupErrors();
      _insecure = null;
      _pasteError = null;
    });
  }

  /// The fields as a configuration string, for Export.
  String _configText() => ServerConfig(
        idServer: _id.text,
        relayServer: _relay.text,
        apiServer: _api.text,
        key: _key.text,
      ).encode();

  /// A typed address on plain HTTP: one the setup didn't have before.
  String? _typedPlainHttp() {
    final before = {
      widget.initial.idServer,
      widget.initial.relayServer,
      widget.initial.apiServer,
    };
    for (final c in [_id, _relay, _api]) {
      final v = c.text.trim();
      if (v.toLowerCase().startsWith('http://') && !before.contains(v)) {
        return v;
      }
    }
    return null;
  }

  /// The host and port of [address], as the warning names it.
  static String _host(String address) {
    var h = address.replaceFirst(RegExp(r'^[a-z]+://', caseSensitive: false), '');
    final slash = h.indexOf('/');
    if (slash > 0) h = h.substring(0, slash);
    return h;
  }

  void _changed() {
    if (_insecure != null) setState(() => _insecure = null);
  }

  @override
  void dispose() {
    _id.dispose();
    _key.dispose();
    _relay.dispose();
    _api.dispose();
    super.dispose();
  }

  /// The docs' example server under each field that names it.
  HandSetupErrors _docsExample() {
    String? check(TextEditingController c) =>
        isDocsExampleServer(c.text) ? tr(docsExampleServerKey) : null;
    return HandSetupErrors(
      idServer: check(_id),
      relayServer: check(_relay),
      apiServer: check(_api),
    );
  }

  Future<void> _save() async {
    final docs = _docsExample();
    if (!docs.isEmpty) {
      setState(() {
        _errors = docs;
        _insecure = null;
        if (docs.relayServer != null || docs.apiServer != null) _more = true;
      });
      return;
    }
    final plain = _typedPlainHttp();
    if (plain != null && plain != _insecure) {
      setState(() {
        _insecure = plain;
        _more = true;
      });
      return;
    }
    setState(() => _busy = true);
    final errors = await widget.onSave(HandSetup(
      idServer: _id.text.trim(),
      key: _key.text.trim(),
      relayServer: _relay.text.trim(),
      apiServer: _api.text.trim(),
    ));
    if (!mounted) return;
    setState(() {
      _busy = false;
      _errors = errors;
      if (errors.relayServer != null || errors.apiServer != null) _more = true;
    });
  }

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    final enabled = !widget.locked && !_busy;
    return NdDialog(
      title: tr('nd-set-up-by-hand'),
      width: 520,
      onClose: widget.onCancel,
      closeTooltip: translate('Close'),
      children: [
        Text(tr('nd-hand-text'), style: t.body.copyWith(
            fontSize: 15, height: 22 / 15, color: context.nd.textMuted)),
        ValueListenableBuilder<TextEditingValue>(
          valueListenable: _id,
          builder: (context, id, _) => Wrap(spacing: 8, runSpacing: 8, children: [
            NdButton(
              label: translate('Import server config'),
              size: NdButtonSize.sm,
              onPressed: enabled ? _paste : null,
            ),
            if (id.text.trim().isNotEmpty)
              NdCopyButton(
                value: _configText,
                label: translate('Export Server Config'),
                copiedLabel: translate('Copied'),
              ),
          ]),
        ),
        if (_pasteError != null)
          NdNotice(tone: NdTone.danger, text: _pasteError!),
        NdField(
          label: tr('nd-hand-server'),
          hint: tr('nd-hand-server-hint'),
          error: _errors.idServer,
          controller: _id,
          enabled: enabled,
          large: true,
          autofocus: true,
          onChanged: (_) => _changed(),
          onSubmitted: (_) => _save(),
        ),
        NdField(
          label: tr('nd-hand-key'),
          hint: tr('nd-hand-key-hint'),
          error: _errors.key,
          controller: _key,
          enabled: enabled,
          large: true,
          mono: true,
          onSubmitted: (_) => _save(),
        ),
        NdDisclosure(
          label: tr('nd-hand-more'),
          open: _more,
          onToggle: () => setState(() => _more = !_more),
          child: Column(children: [
            NdField(
              label: tr('nd-hand-relay'),
              hint: tr('nd-hand-relay-hint'),
              error: _errors.relayServer,
              controller: _relay,
              enabled: enabled,
              onChanged: (_) => _changed(),
            ),
            const SizedBox(height: 16),
            NdField(
              label: tr('nd-hand-api'),
              hint: tr('nd-hand-relay-hint'),
              error: _errors.apiServer,
              controller: _api,
              enabled: enabled,
              onChanged: (_) => _changed(),
            ),
          ]),
        ),
        if (_insecure != null)
          NdNotice(
              tone: NdTone.warning,
              text: tr('nd-invite-insecure', [_host(_insecure!)])),
      ],
      actions: [
        NdButton(label: translate('Cancel'), onPressed: widget.onCancel),
        NdButton.primary(
            label: _insecure != null ? tr('nd-continue-anyway') : tr('nd-save'),
            onPressed: enabled ? _save : null),
      ],
    );
  }
}
