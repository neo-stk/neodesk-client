// Set up by hand showed the system resolver's own words under an address it
// couldn't find ("failed to lookup address information: Name or service not
// known"), in English also in a German app, and so did the proxy dialog.
// Both now say in the app's language that the address wasn't found and what
// to check.

import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/onboarding/docs_server.dart';
import 'package:flutter_hbb/onboarding/setup_by_hand.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

const _resolver =
    'failed to lookup address information: Name or service not known';

void main() {
  test('an address the resolver can\'t find is named in the app\'s words', () {
    useLanguage('de');
    final e = handSetupErrorsFrom([_resolver, 'invalid port value', '', '']);
    expect(e.idServer,
        'NeoDesk findet diese Adresse nicht. Prüfe die Schreibweise und den Port.');
    expect(e.relayServer, e.idServer);
    expect(e.apiServer, isNull);
    expect(e.key, isNull);
  });

  test('the app\'s own errors stay as they are', () {
    useLanguage('en');
    final docs = tr(docsExampleServerKey);
    final e = handSetupErrorsFrom(
        [docs, '', 'API Server: must start with http:// or https://', 'bad key']);
    expect(e.idServer, docs);
    expect(e.relayServer, isNull);
    expect(e.apiServer, 'API Server: must start with http:// or https://');
    expect(e.key, 'bad key');
  });

  test('no errors, nothing shown', () {
    expect(handSetupErrorsFrom(['', '', '', '']).isEmpty, isTrue);
  });

  test('a malformed address is told its form', () {
    useLanguage('de');
    const form = 'Das ist keine Adresse. Nutze Adresse:Port, bei einer '
        'IPv6-Adresse [Adresse]:Port.';
    // The proxy dialog gets the key, Set up by hand its translation
    expect(addressErrorText('nd-address-form'), form);
    expect(addressErrorText(form), form);
  });

  test('the proxy dialog says the same', () {
    useLanguage('de');
    expect(addressErrorText(_resolver),
        'NeoDesk findet diese Adresse nicht. Prüfe die Schreibweise und den Port.');
    expect(addressErrorText(''), isNull);
  });
}
