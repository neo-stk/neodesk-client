// The scam warning (src/onboard/scam_guard.rs): scammers call people,
// pretend to be their bank, Microsoft or the police, and talk them into
// letting them onto the computer. The desktop app warns once before the
// first session nobody vouches for on a computer no server manages, and
// before the first permanent password is set. Each warning shows until the
// person said they understood it. The Android app shows the same texts
// before its screen sharing starts ([ScamWarningCard]).

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/common/widgets/nd/nd_dialog_host.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/server_model.dart' show ClientType;

/// The local options that say the person understood a warning
/// (scam_guard.rs SESSION_SEEN and PASSWORD_SEEN).
const kScamSeenSession = 'nd-scam-warning-session';
const kScamSeenPassword = 'nd-scam-warning-password';

/// Whether an organization's server manages this computer and an
/// administrator allowed it (onboard/mod.rs server_stands_for_callers_in):
/// the installed Companion, or a full client that follows its server's device
/// policy. An app that isn't installed is not a managed computer.
bool ndDeviceManaged() =>
    bind.mainGetCommonSync(key: 'nd-device-managed') == 'true';

/// What Settings shows for "Enable privacy mode" and "Enable blocking user
/// input" with the option's [value] (scam_guard.rs hiding_allowed): what
/// someone chose, and when nobody did, on only on a managed computer,
/// where sessions keep them by default.
bool hidingOptionShownOn(String value, {required bool managed}) =>
    value == 'N' ? false : value.isNotEmpty || managed;

/// The option's value when the owner ticks or clears the box: "Y" for on,
/// so the choice holds where the default is off, and "N" for off.
String hidingOptionValue(bool on) => on ? 'Y' : 'N';

/// Whether the connection window warns for a session: the connection said
/// it may ([eligible], scam_guard.rs), the person has not understood the
/// warning yet ([seen]), the session still runs, and the window can let it
/// in: it came in with the one-time password ([authorized]) or the window
/// offers Allow ([offersAllow]).
bool cmScamWarningDue({
  required bool eligible,
  required bool seen,
  required bool authorized,
  required bool offersAllow,
  bool disconnected = false,
}) =>
    eligible && !seen && !disconnected && (authorized || offersAllow);

/// Whether setting a permanent password warns first: not on a managed
/// computer or in quick support, not when one is set already (changing it
/// keeps working as before), and only until the person understood it.
bool scamWarningBeforePasswordDue({
  required bool managed,
  required bool quickSupport,
  required bool alreadySet,
  required bool seen,
}) =>
    !managed && !quickSupport && !alreadySet && !seen;

/// The key of the warning's text for a session of [type]: what whoever
/// connects can do in it. The password dialog and the Android card say
/// 'nd-scam-text', the text of a session that shows and controls the screen.
String scamWarningTextKey(ClientType type) {
  switch (type) {
    case ClientType.file:
      return 'nd-scam-text-files';
    case ClientType.camera:
      return 'nd-scam-text-camera';
    case ClientType.terminal:
      return 'nd-scam-text-terminal';
    case ClientType.portForward:
      return 'nd-scam-text-port-forward';
    case ClientType.remote:
      return 'nd-scam-text';
  }
}

/// The warning for a session of [type]: its title and text in the danger
/// tone.
class NdScamWarning extends StatelessWidget {
  const NdScamWarning({super.key, this.type = ClientType.remote});

  final ClientType type;

  @override
  Widget build(BuildContext context) => NdNotice(
        tone: NdTone.danger,
        title: tr('nd-scam-title'),
        text: tr(scamWarningTextKey(type)),
      );
}

/// The dialog before the first permanent password: Cancel, or I understand
/// to go on to the password.
class NdScamPasswordDialog extends StatelessWidget {
  const NdScamPasswordDialog(
      {super.key, required this.onCancel, required this.onUnderstood});

  final VoidCallback onCancel;
  final VoidCallback onUnderstood;

  @override
  Widget build(BuildContext context) => NdDialog(
        title: tr('nd-scam-title'),
        width: 480,
        onClose: onCancel,
        closeTooltip: translate('Close'),
        children: [Text(tr('nd-scam-text'), style: context.ndText.body)],
        actions: [
          NdButton(label: translate('Cancel'), onPressed: onCancel),
          NdButton.primary(
              label: tr('nd-scam-understood'), onPressed: onUnderstood),
        ],
      );
}

/// Before the permanent password dialog: warns when it is due and says
/// whether to go on to the password.
Future<bool> scamWarningBeforePassword() async {
  final alreadySet =
      (await bind.mainGetCommon(key: 'permanent-password-set')) == 'true';
  final due = scamWarningBeforePasswordDue(
    managed: ndDeviceManaged(),
    quickSupport: bind.mainOnboardIsQuickSupport(),
    alreadySet: alreadySet,
    seen: bind.mainGetLocalOption(key: kScamSeenPassword) == 'Y',
  );
  if (!due) return true;
  final understood = await showNdDialog<bool>((close, _) =>
      NdScamPasswordDialog(
          onCancel: () => close(false), onUnderstood: () => close(true)));
  if (understood != true) return false;
  await bind.mainSetLocalOption(key: kScamSeenPassword, value: 'Y');
  return true;
}

/// The Android warning before screen sharing starts, with the texts of the
/// desktop warning: the agree button waits [countdown] seconds, and "Don't
/// show again" keeps it from coming back.
class ScamWarningCard extends StatelessWidget {
  const ScamWarningCard({
    super.key,
    required this.countdown,
    required this.dontShowAgain,
    required this.onDontShowAgain,
    required this.onAgree,
    required this.onDecline,
  });

  /// Seconds until the agree button takes a tap; 0 or less for now.
  final int countdown;
  final bool dontShowAgain;
  final ValueChanged<bool> onDontShowAgain;
  final VoidCallback onAgree;
  final VoidCallback onDecline;

  @override
  Widget build(BuildContext context) {
    final locked = countdown > 0;
    final onDanger = context.nd.onDanger;
    return ClipRRect(
      borderRadius: BorderRadius.circular(20.0),
      child: SingleChildScrollView(
        child: Container(
          decoration: BoxDecoration(
            gradient: LinearGradient(
              begin: Alignment.topRight,
              end: Alignment.bottomLeft,
              colors: [context.nd.danger, context.nd.dangerHover],
            ),
          ),
          padding: const EdgeInsets.all(25.0),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(children: [
                Icon(NdIcons.warning, color: onDanger),
                const SizedBox(width: 10),
                Text(
                  translate("Warning"),
                  style: TextStyle(
                      color: onDanger,
                      fontWeight: FontWeight.bold,
                      fontSize: 20.0),
                ),
              ]),
              const SizedBox(height: 20),
              Center(child: Image.asset('assets/scam.png', width: 180)),
              const SizedBox(height: 18),
              Text(
                tr('nd-scam-title'),
                textAlign: TextAlign.center,
                style: TextStyle(
                    color: onDanger, fontWeight: FontWeight.bold, fontSize: 22.0),
              ),
              const SizedBox(height: 18),
              Text(
                tr('nd-scam-text'),
                style: TextStyle(
                    color: onDanger, fontWeight: FontWeight.bold, fontSize: 16.0),
              ),
              const SizedBox(height: 18),
              Row(children: [
                Checkbox(
                  value: dontShowAgain,
                  onChanged: (value) => onDontShowAgain(value == true),
                ),
                Flexible(
                  child: Text(
                    translate("Don't show again"),
                    style: TextStyle(
                        color: onDanger,
                        fontWeight: FontWeight.bold,
                        fontSize: 15.0),
                  ),
                ),
              ]),
              Row(
                mainAxisAlignment: MainAxisAlignment.end,
                children: [
                  _button(
                      context,
                      locked
                          ? '${tr('nd-scam-understood')} (${countdown}s)'
                          : tr('nd-scam-understood'),
                      locked ? null : onAgree),
                  const SizedBox(width: 15),
                  _button(context, translate("Decline"), onDecline),
                ],
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _button(BuildContext context, String label, VoidCallback? onPressed) =>
      Container(
        constraints: const BoxConstraints(maxWidth: 150),
        child: ElevatedButton(
          onPressed: onPressed,
          style: ElevatedButton.styleFrom(backgroundColor: context.nd.accent),
          child: Text(
            label,
            style: const TextStyle(fontWeight: FontWeight.bold, fontSize: 13.0),
            maxLines: 2,
            overflow: TextOverflow.ellipsis,
          ),
        ),
      );
}
