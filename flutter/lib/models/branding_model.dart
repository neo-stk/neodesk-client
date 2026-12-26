import 'dart:async';
import 'dart:io';

import 'package:flutter/painting.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:get/get.dart';
import 'package:path/path.dart' as path;
import 'package:path_provider/path_provider.dart';

/// The server's limit for the logo, 512 kB (512,000 bytes).
const int kBrandingLogoMaxBytes = 512000;

/// The server's limit for the icon, checked again when the file is read.
const int kBrandingIconMaxBytes = 512000;
const _pngSignature = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
const String kBrandingLogoFileName = 'neodesk_branding_logo';

final _brandingLogoExts = <String>{'.png', '.jpg', '.jpeg', '.webp'};

/// The accent an older server sends while its hoster hasn't picked one.
const String kServerDefaultAccent = '#4f6ef7';

/// What the client stored of the branding it applied: enough to decide on
/// the "Powered by NeoDesk" badge.
class AppliedBranding {
  const AppliedBranding({
    this.source = '',
    this.revision = '',
    this.mode = '',
    this.poweredBy = '',
    this.companyName = '',
    this.logo = false,
    this.phone = '',
    this.email = '',
    this.website = '',
    this.accentColor = '',
  });

  /// "server" when the branding came from the server.
  final String source;
  final String revision;

  /// The server's mode: "neodesk", "custom", or empty from an older server.
  final String mode;

  /// The server's badge decision: "Y", "N", "-" when it sent none, empty
  /// before the client read an answer with the field.
  final String poweredBy;
  final String companyName;
  final bool logo;
  final String phone;
  final String email;
  final String website;
  final String accentColor;
}

/// The hoster's name as a window shows it next to the hoster's picture:
/// empty in NeoDesk mode, whatever is stored, so the window shows NeoDesk's
/// own.
String brandedCompanyName(AppliedBranding b) =>
    b.mode.trim().toLowerCase() == 'neodesk' ? '' : b.companyName.trim();

/// Whether the windows show the "Powered by NeoDesk" badge. Every place
/// that shows it asks this.
///
/// - No server branding applied, or NeoDesk mode: never.
/// - The server sent powered_by: exactly when it is true.
/// - It didn't: custom mode shows it. An older server has no mode; there a
///   saved revision with a name other than NeoDesk, a logo, contact details
///   or an accent of its own counts as custom, so an older server is no way
///   to lose the badge.
bool poweredByBadgeShown(AppliedBranding b) {
  if (b.source != kBrandingSourceServer) return false;
  final mode = b.mode.trim().toLowerCase();
  if (mode == 'neodesk') return false;
  if (b.poweredBy == 'Y') return true;
  if (b.poweredBy == 'N') return false;
  if (mode == 'custom') return true;
  final revision = b.revision.trim();
  if (revision.isEmpty || revision == '0') return false;
  final name = b.companyName.trim();
  final accent = b.accentColor.trim().toLowerCase();
  return (name.isNotEmpty && name.toLowerCase() != 'neodesk') ||
      b.logo ||
      b.phone.trim().isNotEmpty ||
      b.email.trim().isNotEmpty ||
      b.website.trim().isNotEmpty ||
      (accent.isNotEmpty && accent != kServerDefaultAccent);
}

/// The options [BrandingModel] reads and [BrandingModel.reloadIfSaved]
/// compares.
const kBrandingOptionKeys = [
  kOptionBrandingCompanyName,
  kOptionBrandingPhone,
  kOptionBrandingEmail,
  kOptionBrandingWebsite,
  kOptionBrandingAccentColor,
  kOptionBrandingBackgroundColor,
  kOptionBrandingSource,
  kOptionBrandingRevision,
  kOptionBrandingMode,
  kOptionBrandingPoweredBy,
  kOptionBrandingLogo,
  kOptionBrandingLogoPath,
  kOptionBrandingIconPath,
];

/// The stored icon's path when the windows may show it: custom branding
/// from the server is applied and the file is still a PNG within the limit.
/// Null otherwise, and the windows show what they showed without an icon.
String? usableBrandingIcon(
    {required String source, required String mode, required String path}) {
  if (source != kBrandingSourceServer) return null;
  if (mode.trim().toLowerCase() == 'neodesk') return null;
  final p = path.trim();
  if (p.isEmpty) return null;
  try {
    final f = File(p);
    if (!f.existsSync()) return null;
    final len = f.lengthSync();
    if (len <= 0 || len > kBrandingIconMaxBytes) return null;
    final raf = f.openSync();
    try {
      final head = raf.readSync(_pngSignature.length);
      for (var i = 0; i < _pngSignature.length; i++) {
        if (i >= head.length || head[i] != _pngSignature[i]) return null;
      }
    } finally {
      raf.closeSync();
    }
    return p;
  } catch (_) {
    return null;
  }
}

/// The picture for a square place in the windows (title bars, the quick
/// support and joining screens): the hoster's icon when there is one, else
/// its logo, else '' for none.
String brandingSquarePath({
  required bool hasIcon,
  required String iconPath,
  required bool hasLogo,
  required String logoPath,
}) {
  if (hasIcon && iconPath.isNotEmpty) return iconPath;
  if (hasLogo && logoPath.isNotEmpty) return logoPath;
  return '';
}

class BrandingModel {
  /// Where the model reads its options: the process's own copy of the
  /// local options. The connection manager reads the saved file instead
  /// ([followSavedFile]): its process keeps the options it started with,
  /// while the main window's process applies the server's branding.
  static String Function(String key) readOption =
      (key) => bind.mainGetLocalOption(key: key);

  /// How often the connection manager looks for branding the main window
  /// saved.
  static const savedCheckInterval = Duration(seconds: 5);

  static Timer? _savedTimer;

  /// For the connection manager: read the branding from the saved local
  /// options and follow what the main window saves there while the window
  /// is open.
  static void followSavedFile() {
    readOption = (key) => bind.mainGetLocalOptionFromFile(key: key);
    if (Get.isRegistered<BrandingModel>()) current.load();
    _savedTimer?.cancel();
    _savedTimer =
        Timer.periodic(savedCheckInterval, (_) => current.reloadIfSaved());
  }

  static BrandingModel get current {
    if (!Get.isRegistered<BrandingModel>()) {
      Get.put(BrandingModel(), permanent: true);
    }
    return Get.find<BrandingModel>();
  }

  final companyName = ''.obs;
  final phone = ''.obs;
  final email = ''.obs;
  final website = ''.obs;
  final hasLogo = false.obs;
  final logoPath = ''.obs;
  final logoEpoch = 0.obs;
  final accentColor = ''.obs;
  final backgroundColor = ''.obs;
  final source = ''.obs;
  final revision = ''.obs;
  final mode = ''.obs;
  final poweredBy = ''.obs;

  /// The hoster's square icon (see [usableBrandingIcon]).
  final hasIcon = false.obs;
  final iconPath = ''.obs;

  /// The logo option, set before [hasLogo] has found the file.
  final logoSet = false.obs;

  /// The model's own reader, which a test passes; null reads through
  /// [BrandingModel.readOption].
  final String Function(String key)? _ownRead;

  BrandingModel({String Function(String key)? readOption})
      : _ownRead = readOption {
    load();
  }

  String _read(String key) => (_ownRead ?? BrandingModel.readOption)(key);

  bool get hasCompanyName => companyName.value.trim().isNotEmpty;

  bool get hasContactOrLogo =>
      hasLogo.value ||
      phone.value.trim().isNotEmpty ||
      email.value.trim().isNotEmpty ||
      website.value.trim().isNotEmpty;

  bool get hasBranding => hasCompanyName || hasContactOrLogo;

  bool get isManagedByServer =>
      _read(kOptionBrandingSource) == kBrandingSourceServer;

  String get managedRevision => _read(kOptionBrandingRevision);

  AppliedBranding get applied => AppliedBranding(
        source: source.value,
        revision: revision.value,
        mode: mode.value,
        poweredBy: poweredBy.value,
        companyName: companyName.value,
        logo: logoSet.value,
        phone: phone.value,
        email: email.value,
        website: website.value,
        accentColor: accentColor.value,
      );

  /// See [poweredByBadgeShown]. Reads observables, so an Obx around the
  /// badge follows the branding.
  bool get showsPoweredBy => poweredByBadgeShown(applied);

  /// The branding options as last loaded, to tell when they changed.
  String _loaded = '';

  String _snapshot() =>
      kBrandingOptionKeys.map((k) => '$k=${_read(k)}').join('\n');

  /// Loads the branding again when the options changed since the last
  /// load; returns whether it did. Unchanged options leave the windows
  /// alone (a load shows the logo afresh).
  bool reloadIfSaved() {
    if (_snapshot() == _loaded) return false;
    load();
    return true;
  }

  void load() {
    _loaded = _snapshot();
    companyName.value = _read(kOptionBrandingCompanyName);
    phone.value = _read(kOptionBrandingPhone);
    email.value = _read(kOptionBrandingEmail);
    website.value = _read(kOptionBrandingWebsite);
    accentColor.value = _read(kOptionBrandingAccentColor);
    backgroundColor.value = _read(kOptionBrandingBackgroundColor);
    source.value = _read(kOptionBrandingSource);
    revision.value = _read(kOptionBrandingRevision);
    mode.value = _read(kOptionBrandingMode);
    poweredBy.value = _read(kOptionBrandingPoweredBy);
    final icon = usableBrandingIcon(
        source: source.value,
        mode: mode.value,
        path: _read(kOptionBrandingIconPath));
    if (icon != null && icon != iconPath.value) logoEpoch.value++;
    iconPath.value = icon ?? '';
    hasIcon.value = icon != null;
    final logoFlag = _read(kOptionBrandingLogo);
    logoSet.value = logoFlag == 'Y';
    if (logoFlag == 'Y') {
      _resolveLogoPath().then((p) {
        if (p != null && File(p).existsSync()) {
          logoPath.value = p;
          hasLogo.value = true;
          logoEpoch.value++;
        } else {
          logoPath.value = '';
          hasLogo.value = false;
        }
      });
    } else {
      logoPath.value = '';
      hasLogo.value = false;
    }
  }

  Future<String?> _resolveLogoPath() async {
    final managedPath = _read(kOptionBrandingLogoPath);
    if (managedPath.isNotEmpty && File(managedPath).existsSync()) {
      return managedPath;
    }
    final dir = await getApplicationSupportDirectory();
    if (!await dir.exists()) return null;
    File? newest;
    DateTime? newestTime;
    await for (final entity in dir.list()) {
      if (entity is! File) continue;
      if (!_isBrandingLogoFile(entity.path)) continue;
      final modified = await entity.lastModified();
      if (newestTime == null || modified.isAfter(newestTime)) {
        newest = entity;
        newestTime = modified;
      }
    }
    return newest?.path;
  }

  bool _isBrandingLogoFile(String filePath) {
    final name = path.basename(filePath);
    if (!name.startsWith(kBrandingLogoFileName)) return false;
    return _brandingLogoExts.contains(path.extension(name).toLowerCase());
  }

  void _evictLogoImage(String filePath) {
    if (filePath.isEmpty) return;
    try {
      PaintingBinding.instance.imageCache.evict(FileImage(File(filePath)));
    } catch (_) {}
  }

  Future<void> _deleteLogoFiles({String? keepPath}) async {
    final dir = await getApplicationSupportDirectory();
    if (!await dir.exists()) return;
    await for (final entity in dir.list()) {
      if (entity is! File) continue;
      if (!_isBrandingLogoFile(entity.path)) continue;
      if (keepPath != null &&
          path.equals(entity.path, keepPath)) {
        continue;
      }
      _evictLogoImage(entity.path);
      try {
        await entity.delete();
      } catch (_) {
        // Windows may briefly lock the previous Image.file; ignore and
        // leave orphan files for the next successful replace.
      }
    }
  }

  /// Returns an error translation key on failure, or null on success.
  Future<String?> setLogoFromPath(String sourcePath) async {
    final ext = path.extension(sourcePath).toLowerCase();
    if (!_brandingLogoExts.contains(ext)) {
      return 'Invalid logo format';
    }
    final src = File(sourcePath);
    if (!await src.exists()) {
      return 'Invalid logo format';
    }
    final len = await src.length();
    if (len <= 0 || len > kBrandingLogoMaxBytes) {
      return 'Logo too large';
    }

    final previousPath = logoPath.value;
    final dir = await getApplicationSupportDirectory();
    if (!await dir.exists()) {
      await dir.create(recursive: true);
    }

    // Unique destination avoids Flutter Image cache + Windows file locks
    // when replacing a logo that is still displayed from the old path.
    final stamp = DateTime.now().millisecondsSinceEpoch;
    final dest =
        path.join(dir.path, '${kBrandingLogoFileName}_$stamp$ext');
    await src.copy(dest);

    // The path is new with every logo, so the other windows see the change
    await bind.mainSetLocalOption(key: kOptionBrandingLogoPath, value: dest);
    await bind.mainSetLocalOption(key: kOptionBrandingLogo, value: 'Y');
    logoSet.value = true;
    logoPath.value = dest;
    hasLogo.value = true;
    logoEpoch.value++;

    if (previousPath.isNotEmpty) {
      _evictLogoImage(previousPath);
    }
    await _deleteLogoFiles(keepPath: dest);
    return null;
  }

  Future<void> removeLogo() async {
    final previousPath = logoPath.value;
    logoPath.value = '';
    hasLogo.value = false;
    logoEpoch.value++;
    if (previousPath.isNotEmpty) {
      _evictLogoImage(previousPath);
    }
    await _deleteLogoFiles();
    await bind.mainSetLocalOption(key: kOptionBrandingLogo, value: '');
    await bind.mainSetLocalOption(key: kOptionBrandingLogoPath, value: '');
    logoSet.value = false;
  }

  Future<void> save({
    required String company,
    required String phoneValue,
    required String emailValue,
    required String websiteValue,
    required String accentValue,
    required String backgroundValue,
  }) async {
    final c = company.trim();
    final p = phoneValue.trim();
    final e = emailValue.trim();
    final w = websiteValue.trim();
    final accent = accentValue.trim();
    final background = backgroundValue.trim();
    await bind.mainSetLocalOption(key: kOptionBrandingCompanyName, value: c);
    await bind.mainSetLocalOption(key: kOptionBrandingPhone, value: p);
    await bind.mainSetLocalOption(key: kOptionBrandingEmail, value: e);
    await bind.mainSetLocalOption(key: kOptionBrandingWebsite, value: w);
    await bind.mainSetLocalOption(key: kOptionBrandingAccentColor, value: accent);
    await bind.mainSetLocalOption(
        key: kOptionBrandingBackgroundColor, value: background);
    companyName.value = c;
    phone.value = p;
    email.value = e;
    website.value = w;
    accentColor.value = accent;
    backgroundColor.value = background;
  }

  Future<void> clear() async {
    await bind.mainSetLocalOption(key: kOptionBrandingCompanyName, value: '');
    await bind.mainSetLocalOption(key: kOptionBrandingPhone, value: '');
    await bind.mainSetLocalOption(key: kOptionBrandingEmail, value: '');
    await bind.mainSetLocalOption(key: kOptionBrandingWebsite, value: '');
    await bind.mainSetLocalOption(key: kOptionBrandingAccentColor, value: '');
    await bind.mainSetLocalOption(
        key: kOptionBrandingBackgroundColor, value: '');
    await removeLogo();
    companyName.value = '';
    phone.value = '';
    email.value = '';
    website.value = '';
    accentColor.value = '';
    backgroundColor.value = '';
  }

  /// Branding accent, or [fallback] when the stored value is empty or not hex.
  Color accentOr(Color fallback) =>
      parseHexColor(accentColor.value) ?? fallback;

  /// Branding element background, or [fallback] when unset or invalid.
  Color backgroundOr(Color fallback) =>
      parseHexColor(backgroundColor.value) ?? fallback;

  /// `#RRGGBB` or `#AARRGGBB` (leading `#` optional).
  static Color? parseHexColor(String raw) {
    var s = raw.trim();
    if (s.isEmpty) return null;
    if (s.startsWith('#')) s = s.substring(1);
    if (s.length == 6) s = 'FF$s';
    if (s.length != 8) return null;
    final value = int.tryParse(s, radix: 16);
    if (value == null) return null;
    return Color(value);
  }

  static String normalizeWebsiteUrl(String raw) {
    final trimmed = raw.trim();
    if (trimmed.isEmpty) return trimmed;
    final lower = trimmed.toLowerCase();
    if (lower.startsWith('http://') || lower.startsWith('https://')) {
      return trimmed;
    }
    return 'https://$trimmed';
  }
}
