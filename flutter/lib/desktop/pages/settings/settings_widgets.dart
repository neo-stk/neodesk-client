// The settings page's parts (DESIGN.md, Settings) as widgets without app
// state, shared by the app and the screenshot tests.

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show ServerConfig, translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';

class SettingsNavItem<T> {
  const SettingsNavItem(this.value, this.label, {this.dividerBefore = false});
  final T value;
  final String label;
  final bool dividerBefore;
}

/// The navigation column: search field, the groups, About after a rule.
class SettingsNav<T> extends StatelessWidget {
  const SettingsNav({
    super.key,
    required this.items,
    required this.value,
    required this.onChanged,
    required this.search,
  });

  final List<SettingsNavItem<T>> items;
  final T? value;
  final ValueChanged<T> onChanged;
  final Widget search;

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    return Container(
      width: 224,
      decoration: BoxDecoration(
        color: c.bgSubtle,
        border: Border(right: BorderSide(color: c.rule)),
      ),
      padding: const EdgeInsets.fromLTRB(12, 16, 12, 16),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          search,
          const SizedBox(height: 14),
          for (final item in items) ...[
            if (item.dividerBefore)
              Padding(
                padding: const EdgeInsets.symmetric(vertical: 10),
                child: Container(height: 1, color: c.rule),
              ),
            _NavItem(
              label: item.label,
              selected: item.value == value,
              onTap: () => onChanged(item.value),
              style: t.label.copyWith(fontSize: 15, height: 22 / 15),
            ),
          ],
        ],
      ),
    );
  }
}

class _NavItem extends StatefulWidget {
  const _NavItem(
      {required this.label,
      required this.selected,
      required this.onTap,
      required this.style});
  final String label;
  final bool selected;
  final VoidCallback onTap;
  final TextStyle style;

  @override
  State<_NavItem> createState() => _NavItemState();
}

class _NavItemState extends State<_NavItem> {
  bool _hover = false;

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    void move(TraversalDirection d) =>
        FocusManager.instance.primaryFocus?.focusInDirection(d);
    // A page of Settings: Tab or Up / Down to reach it, Enter to open it.
    return Padding(
      padding: const EdgeInsets.only(bottom: 2),
      child: NdPressable(
        label: widget.label,
        selected: widget.selected,
        onHover: (v) => setState(() => _hover = v),
        onPressed: widget.onTap,
        keys: {
          const SingleActivator(LogicalKeyboardKey.arrowDown): () =>
              move(TraversalDirection.down),
          const SingleActivator(LogicalKeyboardKey.arrowUp): () =>
              move(TraversalDirection.up),
        },
        child: Container(
          constraints: const BoxConstraints(minHeight: 36),
          decoration: BoxDecoration(
            color: widget.selected || _hover ? c.hover : Colors.transparent,
            borderRadius: NdSize.r,
          ),
          child: Row(children: [
            Container(
              width: 3,
              height: 20,
              color: widget.selected ? c.accent : Colors.transparent,
            ),
            const SizedBox(width: 9),
            Expanded(child: Text(widget.label, style: widget.style)),
          ]),
        ),
      ),
    );
  }
}

/// The Server page's sentence: where this computer connects to, and that
/// an invite set it up only when one did. [console] is the console the join
/// came from (the option neodesk-console), empty without a join.
String serverPageLead(String console) {
  final lead = tr('nd-set-server-lead');
  if (console.trim().isEmpty) return lead;
  // Chinese and Japanese set no space between sentences.
  final gap = lead.endsWith('。') ? '' : ' ';
  return '$lead$gap${tr('nd-set-server-lead-invite')}';
}

/// The language code the app speaks without a language of its own, for the
/// system's [locale] ("de_DE", "de-DE", "zh-Hans-TW"): what resolve_lang in
/// src/lang.rs picks for an empty saved language.
String systemLanguageCode(String locale) {
  final l = locale.toLowerCase();
  if (l.startsWith('zh')) return l.contains('tw') ? 'zh-tw' : 'zh-cn';
  return l.split('-').first.split('_').first;
}

/// The Language select's first entry: "System (<language>)", the language
/// the app speaks for the system's [locale]. [langs] maps codes to the
/// names main_get_langs gives ("Deutsch (de)"). A language the app has no
/// texts for (or hides, as CJK on Linux ARM) is English, as the app shows it.
String systemLanguageLabel(String locale, Map<String, String> langs) {
  final name = langs[systemLanguageCode(locale)] ?? langs['en'] ?? 'English';
  final plain = name.replaceFirst(RegExp(r' \([a-z-]+\)$'), '');
  return '${tr('nd-set-system')} ($plain)';
}

/// A group page: title, one sentence, then the sections. 32 / 56 padding,
/// at most 680 wide.
class SettingsGroupPage extends StatelessWidget {
  const SettingsGroupPage({
    super.key,
    required this.title,
    required this.lead,
    required this.children,
    this.controller,
  });

  final String title;
  final String lead;
  final List<Widget> children;
  final ScrollController? controller;

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    return SingleChildScrollView(
      controller: controller,
      padding: const EdgeInsets.fromLTRB(56, 32, 56, 48),
      child: Align(
        alignment: Alignment.topLeft,
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 680),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              Text(title, style: t.title),
              const SizedBox(height: 8),
              Text(lead, style: t.lead),
              ...children,
            ],
          ),
        ),
      ),
    );
  }
}

/// A section: heading, one sentence, rows.
class SettingsSection extends StatelessWidget {
  const SettingsSection({
    super.key,
    required this.title,
    this.lead,
    required this.children,
    this.trailing,
  });

  final String title;
  final String? lead;
  final List<Widget> children;
  final List<Widget>? trailing;

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    return Padding(
      padding: const EdgeInsets.only(top: 36),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(children: [
            Expanded(child: Text(title, style: t.heading.copyWith(fontSize: 17))),
            ...?trailing,
          ]),
          if (lead != null && lead!.isNotEmpty) ...[
            const SizedBox(height: 4),
            Text(lead!, style: t.body.copyWith(color: context.nd.textMuted)),
          ],
          const SizedBox(height: 8),
          ...children,
        ],
      ),
    );
  }
}

/// One setting: label, a one-line description, the control at the end.
class SettingsRow extends StatelessWidget {
  const SettingsRow({
    super.key,
    required this.label,
    this.description,
    this.control,
    this.enabled = true,
    this.below,
    this.rule = true,
  });

  final String label;
  final String? description;
  final Widget? control;
  final bool enabled;

  /// Extra content under the label (a field, a folder path).
  final Widget? below;
  final bool rule;

  /// The row's control, named by the row's label when it has no name of
  /// its own: a switch, a choice or a select beside the label is otherwise
  /// read as "toggle button, on" with nothing to say what it switches.
  Widget? get _namedControl {
    final w = control;
    if (w is NdSwitch && w.semanticLabel == null) {
      return NdSwitch(
          key: w.key, value: w.value, onChanged: w.onChanged, semanticLabel: label);
    }
    if (w is NdSelect && w.semanticLabel == null) {
      return w.withSemanticLabel(label);
    }
    if (w is NdSegmented && w.semanticLabel == null) {
      return w.withSemanticLabel(label);
    }
    return w;
  }

  @override
  Widget build(BuildContext context) {
    final c = context.nd;
    final t = context.ndText;
    final control = _namedControl;
    return Container(
      constraints: const BoxConstraints(minHeight: 58),
      padding: const EdgeInsets.symmetric(vertical: 10),
      decoration: BoxDecoration(
        border: rule ? Border(bottom: BorderSide(color: c.rule)) : null,
      ),
      child: Opacity(
        opacity: enabled ? 1 : 0.45,
        child: Row(
          crossAxisAlignment: CrossAxisAlignment.center,
          children: [
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                mainAxisSize: MainAxisSize.min,
                children: [
                  Text(label,
                      style: t.label.copyWith(
                          fontSize: 15,
                          height: 22 / 15,
                          fontWeight: FontWeight.w600)),
                  if (description != null && description!.isNotEmpty) ...[
                    const SizedBox(height: 2),
                    Text(description!,
                        style: t.body.copyWith(color: c.textMuted)),
                  ],
                  if (below != null) ...[const SizedBox(height: 8), below!],
                ],
              ),
            ),
            if (control != null) ...[const SizedBox(width: 24), control],
          ],
        ),
      ),
    );
  }
}

/// A number field with Apply at the end of a settings row (the direct
/// access port, the inactivity timeout). Apply is on once the text differs
/// from [value] and hands the text to [onApply].
class SettingsApplyField extends StatefulWidget {
  const SettingsApplyField({
    super.key,
    required this.value,
    required this.placeholder,
    required this.semanticLabel,
    required this.onApply,
    this.enabled = true,
    this.inputFormatters,
  });

  final String value;
  final String placeholder;
  final String semanticLabel;
  final Future<void> Function(String text) onApply;
  final bool enabled;
  final List<TextInputFormatter>? inputFormatters;

  @override
  State<SettingsApplyField> createState() => _SettingsApplyFieldState();
}

class _SettingsApplyFieldState extends State<SettingsApplyField> {
  late final TextEditingController _controller =
      TextEditingController(text: widget.value);
  late String _applied = widget.value;

  @override
  void didUpdateWidget(covariant SettingsApplyField old) {
    super.didUpdateWidget(old);
    if (old.value != widget.value && _controller.text == _applied) {
      _controller.text = widget.value;
      _applied = widget.value;
    }
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final changed = _controller.text != _applied;
    return Row(mainAxisSize: MainAxisSize.min, children: [
      NdField(
        width: 95,
        controller: _controller,
        enabled: widget.enabled,
        placeholder: widget.placeholder,
        semanticLabel: widget.semanticLabel,
        inputFormatters: widget.inputFormatters,
        onChanged: (_) => setState(() {}),
      ),
      const SizedBox(width: 8),
      NdButton(
        label: translate('Apply'),
        size: NdButtonSize.sm,
        onPressed: widget.enabled && changed
            ? () async {
                final text = _controller.text;
                await widget.onApply(text);
                if (mounted) setState(() => _applied = text);
              }
            : null,
      ),
    ]);
  }
}

/// The lock notice above Security and the Server connection settings.
class SettingsLockNotice extends StatelessWidget {
  const SettingsLockNotice({super.key, required this.onUnlock});
  final VoidCallback onUnlock;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.only(top: 24),
      child: NdNotice(
        tone: NdTone.warning,
        icon: NdIcons.lock,
        text: tr('nd-set-locked'),
        action: NdButton(
            label: tr('nd-set-unlock'),
            size: NdButtonSize.sm,
            onPressed: onUnlock),
      ),
    );
  }
}

/// Allow connections to this computer, on Security. Off while the page is
/// locked, as every other control under the lock notice. The page names the
/// row ([label], [description]), as it names its other settings.
class AllowConnectionsRow extends StatelessWidget {
  const AllowConnectionsRow({
    super.key,
    required this.label,
    this.description,
    required this.on,
    required this.locked,
    required this.onChanged,
  });

  final String label;
  final String? description;
  final bool on;
  final bool locked;
  final ValueChanged<bool> onChanged;

  @override
  Widget build(BuildContext context) => SettingsRow(
        label: label,
        description: description,
        control: NdSwitch(value: on, onChanged: locked ? null : onChanged),
      );
}

/// The Server group's buttons under the addresses: Join a server, Set up by
/// hand, Pair with code and, with a key, Copy key, for the [config] the
/// summary shows. While the page is locked (an installed computer before
/// Unlock) and the computer has a server, the three that change the server
/// are off, as the Connection settings under the lock are. Without a server
/// ("No server yet") they work without Unlock: the first setup, such as
/// pairing a fresh Companion as the console's pairing page says, needs no
/// administrator.
List<Widget> serverSummaryActions({
  required bool locked,
  required ServerConfig config,
  required VoidCallback onJoin,
  required VoidCallback onSetUpByHand,
  required VoidCallback onPair,
  required VoidCallback onCopyKey,
}) {
  final off = locked && ServerSummary.isSet(config.idServer);
  return [
    NdButton(label: tr('nd-join-a-server'), onPressed: off ? null : onJoin),
    NdButton(
        label: tr('nd-set-up-by-hand'), onPressed: off ? null : onSetUpByHand),
    NdButton(label: tr('nd-set-pair-code'), onPressed: off ? null : onPair),
    if (config.key.isNotEmpty)
      NdButton(
        label: tr('nd-set-copy-key'),
        kind: NdButtonKind.ghost,
        onPressed: onCopyKey,
      ),
  ];
}

/// The top of the Server group: status, how it was set up, the addresses
/// and key, and the ways to change them.
class ServerSummary extends StatelessWidget {
  const ServerSummary({
    super.key,
    required this.connected,
    required this.server,
    required this.relay,
    required this.api,
    required this.keyText,
    this.joinedLine,
    this.tokenLine,
    this.onAllow,
    this.allowCommand = '',
    this.staffAsk = false,
    required this.actions,
  });

  final bool connected;
  final String server;
  final String relay;
  final String api;
  final String keyText;
  final String? joinedLine;
  final String? tokenLine;

  /// Set while an administrator still has to allow the server full rights.
  final VoidCallback? onAllow;

  /// The command for it where the page has no button (Linux and macOS).
  final String allowCommand;

  /// Whether the organization lets its staff connect without asking, which
  /// waits for that too.
  final bool staffAsk;
  final List<Widget> actions;

  static String shortKey(String key) =>
      key.length > 18 ? '${key.substring(0, 8)}…${key.substring(key.length - 6)}' : key;

  /// Whether the computer has a server: an ID server set, by hand, a join,
  /// a pairing, the installer or a custom config. Without one the summary
  /// says "No server yet".
  static bool isSet(String server) => server.isNotEmpty;

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    final c = context.nd;
    final none = tr('nd-set-not-set');
    return Padding(
      padding: const EdgeInsets.only(top: 28),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          NdStatus(
            kind: !isSet(server)
                ? NdStatusKind.offline
                : (connected ? NdStatusKind.good : NdStatusKind.bad),
            text: !isSet(server)
                ? tr('nd-set-no-server')
                : (connected
                    ? tr('nd-set-connected-to', [server])
                    : tr('nd-set-not-connected', [server])),
            style: t.body.copyWith(fontSize: 15, height: 22 / 15),
          ),
          if (joinedLine != null)
            Padding(
              padding: const EdgeInsets.only(left: 16, top: 2),
              child: Text(joinedLine!,
                  style: t.body.copyWith(color: c.textMuted)),
            ),
          const SizedBox(height: 18),
          NdFacts(labelWidth: 118, facts: [
            NdFact(tr('nd-set-server-address'), server.isEmpty ? none : server),
            NdFact(tr('nd-set-relay'),
                relay.isEmpty ? tr('nd-set-same-as-server') : relay),
            NdFact(tr('nd-set-api'), api.isEmpty ? none : api),
            NdFact(tr('nd-set-key'), keyText.isEmpty ? none : '',
                child: keyText.isEmpty
                    ? null
                    : Tooltip(
                        message: keyText,
                        child: Text(shortKey(keyText),
                            style: t.mono.copyWith(fontSize: 14, height: 20 / 14)),
                      )),
            if (tokenLine != null) NdFact(tr('nd-set-device-token'), tokenLine!),
          ]),
          const SizedBox(height: 16),
          if (onAllow != null || allowCommand.isNotEmpty) ...[
            Text(
                [
                  tr('nd-server-rights-open'),
                  if (staffAsk) tr('nd-server-rights-staff'),
                ].join(' '),
                style: t.body),
            const SizedBox(height: 8),
            if (onAllow != null)
              NdButton(
                  label: tr('nd-allow'),
                  kind: NdButtonKind.primary,
                  onPressed: onAllow)
            else
              SelectableText(allowCommand,
                  style: t.mono.copyWith(fontSize: 14, height: 20 / 14)),
            const SizedBox(height: 16),
          ],
          Wrap(spacing: 8, runSpacing: 8, children: actions),
        ],
      ),
    );
  }
}

class AboutFacts {
  const AboutFacts({
    required this.version,
    required this.buildDate,
    required this.id,
    required this.fingerprint,
  });
  final String version;
  final String buildDate;
  final String id;
  final String fingerprint;
}

/// The app names of NeoDesk's own builds, also the names before the rename
/// that custom configs of older servers still set, and quick support's. A
/// custom client config that sets another name makes a branded build.
const kNeoDeskOwnAppNames = {
  'NeoDesk Desktop',
  'NeoDesk Companion',
  'NeoDesk Client',
  'NeoDesk Support Agent',
  'NeoDesk Quick Support',
};

/// What About's Discord link does: [open] in NeoDesk's own builds, nothing
/// (no row) in a branded one, whose users belong to whoever branded it:
/// another [appName], or a company's name, contact or logo
/// ([companyBranded]).
VoidCallback? aboutCommunityLink(
        {required String appName,
        required bool companyBranded,
        required VoidCallback open}) =>
    kNeoDeskOwnAppNames.contains(appName) && !companyBranded ? open : null;

/// Opens [url] with [launch]. When nothing opens it (Linux without a
/// browser set up for links), puts it on the clipboard with [copy] and says
/// so with the address through [say], instead of doing nothing.
Future<void> openLinkOrShowAddress(String url,
    {required Future<bool> Function(String url) launch,
    required void Function(String url) copy,
    required void Function(String message) say}) async {
  var opened = false;
  try {
    opened = await launch(url);
  } catch (_) {}
  if (opened) return;
  copy(url);
  say(tr('nd-link-copied', [url]));
}

/// The file with the licence of NeoDesk and of everything in the package,
/// which build.py puts into the app's folder.
String licenceFilePath(String executable, {required bool macOS}) {
  final separator = executable.contains(r'\') ? r'\' : '/';
  final folder = executable.substring(0, executable.lastIndexOf(separator));
  return macOS
      ? '${folder.substring(0, folder.lastIndexOf('/'))}/Resources/THIRD-PARTY-LICENSES.txt'
      : '$folder${separator}THIRD-PARTY-LICENSES.txt';
}

/// Opens the licence file; the AGPL's page where a build has none or
/// nothing opens text files.
Future<void> openLicences(String path,
    {required bool Function(String path) exists,
    required Future<bool> Function(Uri uri) launch}) async {
  if (exists(path)) {
    try {
      if (await launch(Uri.file(path, windows: path.contains(r'\')))) return;
    } catch (_) {}
  }
  await launch(Uri.parse('https://www.gnu.org/licenses/agpl-3.0.html'));
}

/// About: the logo, the facts, Check for updates and the copyright line.
class AboutView extends StatelessWidget {
  const AboutView({
    super.key,
    required this.facts,
    required this.onViewLicence,
    required this.onSource,
    required this.onUpstream,
    required this.onCheckUpdates,
    this.onCommunity,
    this.updateResult,
    this.updateActionLabel,
    this.onUpdateAction,
    this.checking = false,
    this.sourceLabel = 'github.com/neodeskapp/neodesk-client',
    this.poweredBy,
  });

  final AboutFacts facts;
  final VoidCallback onViewLicence;
  final VoidCallback onSource;
  final VoidCallback onUpstream;
  final VoidCallback onCheckUpdates;
  /// Opens the NeoDesk Discord; no Help row without it.
  final VoidCallback? onCommunity;
  final String? updateResult;
  /// The button a found release gets next to the result: Update to <version>
  /// where the app updates itself, Download <version> elsewhere.
  final String? updateActionLabel;
  final VoidCallback? onUpdateAction;
  /// A check is running: the button waits.
  final bool checking;
  final String sourceLabel;

  /// The "Powered by NeoDesk" badge (NdPoweredBy), under the copyright.
  final Widget? poweredBy;

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    final c = context.nd;
    return SingleChildScrollView(
      padding: const EdgeInsets.fromLTRB(56, 32, 56, 48),
      child: Align(
        alignment: Alignment.topLeft,
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 560),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const NdWordmark(height: 34),
              const SizedBox(height: 24),
              NdFacts(labelWidth: 102, facts: [
                NdFact(tr('nd-about-version'), facts.version),
                NdFact(tr('nd-about-build'), facts.buildDate),
                NdFact(tr('nd-fact-id'), formatGroupedId(facts.id), mono: true),
                // The core has a fingerprint only once a server confirmed
                // this computer's key; before that the row stays out.
                if (facts.fingerprint.isNotEmpty)
                  NdFact(tr('nd-about-fingerprint'), facts.fingerprint,
                      mono: true),
                NdFact(tr('nd-about-licence'), '',
                    child: Row(children: [
                      Text('AGPL-3.0', style: t.body),
                      const SizedBox(width: 12),
                      NdButton.link(
                          label: tr('nd-about-view-licence'),
                          onPressed: onViewLicence),
                    ])),
                NdFact(tr('nd-about-source'), '',
                    child: Align(
                      alignment: Alignment.centerLeft,
                      child: NdButton.link(label: sourceLabel, onPressed: onSource),
                    )),
                NdFact(tr('nd-about-based-on'), '',
                    child: Align(
                      alignment: Alignment.centerLeft,
                      child: NdButton.link(label: 'RustDesk', onPressed: onUpstream),
                    )),
                if (onCommunity != null)
                  NdFact(tr('nd-about-help'), '',
                      child: Row(children: [
                        Icon(NdIcons.forum, size: 18, color: c.textMuted),
                        const SizedBox(width: 6),
                        NdButton.link(
                            label: tr('nd-about-community'),
                            onPressed: onCommunity),
                      ])),
              ]),
              const SizedBox(height: 20),
              Wrap(
                  spacing: 12,
                  runSpacing: 8,
                  crossAxisAlignment: WrapCrossAlignment.center,
                  children: [
                    if (updateActionLabel != null && onUpdateAction != null)
                      NdButton.primary(
                          label: updateActionLabel!,
                          onPressed: onUpdateAction),
                    NdButton(
                        label: tr('nd-about-check'),
                        onPressed: checking ? null : onCheckUpdates),
                    if (updateResult != null)
                      Text(updateResult!,
                          style: t.body.copyWith(color: c.textMuted)),
                  ]),
              const SizedBox(height: 24),
              Text(tr('nd-about-copyright'),
                  style: t.body.copyWith(color: c.textMuted)),
              if (poweredBy != null) ...[
                const SizedBox(height: 14),
                poweredBy!,
              ],
            ],
          ),
        ),
      ),
    );
  }
}

/// An ID in groups of three; leaves other text as it is.
String formatGroupedId(String id) {
  final digits = id.replaceAll(' ', '');
  if (!RegExp(r'^\d+$').hasMatch(digits)) return id;
  final b = StringBuffer();
  for (var i = 0; i < digits.length; i++) {
    if (i > 0 && (digits.length - i) % 3 == 0) b.write(' ');
    b.write(digits[i]);
  }
  return b.toString();
}

/// One search hit: the setting, where it lives, and its description.
class SettingsSearchHit {
  const SettingsSearchHit(
      {required this.label, required this.path, this.description, this.onTap});
  final String label;
  final String path;
  final String? description;
  final VoidCallback? onTap;
}

/// The right side of Settings: the [pages], or the search [results] over
/// them while [searching]. It fills the room it gets, so a short list of
/// results starts at the top as a page does instead of in the middle.
class SettingsContent extends StatelessWidget {
  const SettingsContent(
      {super.key,
      required this.searching,
      required this.pages,
      required this.results});
  final bool searching;
  final Widget pages;
  final Widget results;

  @override
  Widget build(BuildContext context) {
    return Stack(fit: StackFit.expand, children: [
      Offstage(offstage: searching, child: pages),
      if (searching) results,
    ]);
  }
}

class SettingsSearchResults extends StatelessWidget {
  const SettingsSearchResults({super.key, required this.query, required this.hits});
  final String query;
  final List<SettingsSearchHit> hits;

  @override
  Widget build(BuildContext context) {
    final t = context.ndText;
    final c = context.nd;
    return SingleChildScrollView(
      padding: const EdgeInsets.fromLTRB(56, 32, 56, 48),
      child: Align(
        alignment: Alignment.topLeft,
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 680),
          child: hits.isEmpty
              ? Text(tr('nd-set-search-none', [query]), style: t.lead)
              : Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    for (final h in hits)
                      NdPressable(
                        onPressed: h.onTap,
                        label: h.label,
                        hint: [
                          h.path,
                          if ((h.description ?? '').isNotEmpty) h.description!,
                        ].join('. '),
                        child: SettingsRow(
                          label: h.label,
                          description: [
                            h.path,
                            if ((h.description ?? '').isNotEmpty) h.description!,
                          ].join('\n'),
                          control: Icon(NdIcons.chevronRight,
                              size: 18, color: c.textMuted),
                        ),
                      ),
                  ],
                ),
        ),
      ),
    );
  }
}

/// translate() of [key], or null when no language has text for it.
String? translateOrNull(String key) {
  final v = translate(key);
  return v == key ? null : v;
}
