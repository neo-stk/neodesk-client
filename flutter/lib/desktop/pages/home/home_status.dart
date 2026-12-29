// The status line of Home: what the service and the server say about this
// computer, in the order that tells the person what is true.

import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart';
import 'package:flutter_hbb/models/state_model.dart' show SvcStatus;
import 'package:flutter_hbb/onboarding/onboarding_service.dart'
    show serverHostOf;

/// What the service reports, as the status line reads it.
class HomeStatusFacts {
  const HomeStatusFacts({
    required this.server,
    required this.status,
    this.reason = '',
    this.standing = '',
    this.serviceStopped = false,
    this.noServer = false,
    this.proxy = '',
  });

  /// The server's host, as people know it.
  final String server;

  /// The service's online state: ready only once the signal server took
  /// this computer's key.
  final SvcStatus status;

  /// The status reason of the connect status (deployment_required,
  /// ipc_disconnected, proxy_unusable, ...).
  final String reason;

  /// The option neodesk-device-standing: what the server last said about
  /// this computer (banned, enrollment, its reason, signal).
  final String standing;

  /// Connections to this computer are paused (the option stop-service).
  final bool serviceStopped;

  /// No server is set up.
  final bool noServer;

  /// The proxy this computer connects through ([homeProxyName]), empty
  /// without one.
  final String proxy;
}

/// Host and port of the proxy [address] from the settings, without the
/// scheme and without a user name and password somebody typed into it.
String homeProxyName(String address) {
  var host = address.trim().replaceFirst(RegExp(r'^[a-zA-Z0-9+.-]+://'), '');
  host = host.substring(host.lastIndexOf('@') + 1);
  final end = host.indexOf(RegExp(r'[/?#]'));
  return end < 0 ? host : host.substring(0, end);
}

/// The server on the status line, as people know it: the support team's
/// name when the server's branding gives one ([company]), else the host of
/// the API server [apiServer] (the console's address), else the host of the
/// ID server [idServer], which is often a relay host people never see.
/// Without scheme, path or port.
String homeServerName(
    {required String apiServer, required String idServer, String company = ''}) {
  final name = company.trim();
  if (name.isNotEmpty && name.toLowerCase() != 'neodesk') return name;
  return serverHostOf(apiServer.trim().isNotEmpty ? apiServer : idServer);
}

Map<String, dynamic> _standingOf(String raw) {
  try {
    final value = jsonDecode(raw);
    if (value is Map<String, dynamic>) return value;
  } catch (_) {}
  return const {};
}

/// The status line for [facts]. A computer the signal server took is ready,
/// even while an older answer of the enrollment API still says it waits.
HomeStatus homeStatusOf(
  HomeStatusFacts facts, {
  VoidCallback? onTurnOn,
  VoidCallback? onSetUp,
  VoidCallback? onTryNow,
  VoidCallback? onStartService,
  VoidCallback? onProxySettings,
}) {
  final server = facts.server;
  if (facts.serviceStopped) {
    return HomeStatus(NdStatusKind.offline, tr('nd-home-status-paused'),
        linkLabel: tr('nd-home-accept'), onLink: onTurnOn);
  }
  if (facts.noServer) {
    return HomeStatus(NdStatusKind.bad, tr('nd-home-status-no-server'),
        linkLabel: tr('nd-set-up-by-hand'), onLink: onSetUp);
  }
  final standing = _standingOf(facts.standing);
  final said = standing['reason'] as String? ?? '';
  String withReason(String text) => said.isEmpty
      ? text
      : '$text ${tr('nd-home-status-server-says', [said])}';
  if (standing['banned'] == true) {
    return HomeStatus(
        NdStatusKind.bad, withReason(tr('nd-home-status-banned', [server])));
  }
  if (standing['enrollment'] == 'rejected') {
    return HomeStatus(
        NdStatusKind.bad, withReason(tr('nd-home-status-removed', [server])));
  }
  if (standing['signal'] == 'refused') {
    return HomeStatus(
        NdStatusKind.bad, tr('nd-home-status-key-refused', [server]));
  }
  if (facts.status == SvcStatus.ready) {
    return HomeStatus(NdStatusKind.good, tr('nd-home-status-ready', [server]));
  }
  if (standing['enrollment'] == 'pending' ||
      standing['signal'] == 'pending' ||
      facts.reason == 'deployment_required') {
    return HomeStatus(NdStatusKind.wait, tr('nd-home-status-approval'));
  }
  if (facts.reason == 'ipc_disconnected') {
    // The window of an installed client waits for its service, which holds
    // this computer's key, and offers to start it.
    return HomeStatus(NdStatusKind.bad, tr('nd-home-status-no-service'),
        linkLabel: onStartService == null ? null : tr('nd-home-start-service'),
        onLink: onStartService);
  }
  if (facts.status == SvcStatus.connecting) {
    return HomeStatus(
        NdStatusKind.wait, tr('nd-home-status-connecting', [server]));
  }
  if (facts.reason == 'proxy_unusable') {
    // Without the address: one that can't be read may hold a password.
    return HomeStatus(NdStatusKind.bad, tr('nd-home-status-proxy-unusable'),
        linkLabel:
            onProxySettings == null ? null : tr('nd-home-proxy-settings'),
        onLink: onProxySettings);
  }
  if (facts.proxy.isNotEmpty) {
    return HomeStatus(NdStatusKind.bad,
        tr('nd-home-status-offline-proxy', [server, facts.proxy]),
        linkLabel:
            onProxySettings == null ? null : tr('nd-home-proxy-settings'),
        onLink: onProxySettings);
  }
  return HomeStatus(NdStatusKind.bad, tr('nd-home-status-offline', [server]),
      linkLabel: tr('nd-home-try-now'), onLink: onTryNow);
}
