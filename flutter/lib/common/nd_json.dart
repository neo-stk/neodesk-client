/// Reading loose JSON: what a server, an option or an older version wrote.
library;

import 'dart:convert';

/// The JSON object in [raw]; empty when it holds none.
Map<String, dynamic> jsonObject(String raw) {
  try {
    final value = jsonDecode(raw);
    if (value is Map<String, dynamic>) return value;
  } catch (_) {}
  return const {};
}

/// [v] as text, empty for none.
String jsonText(Object? v) => v == null ? '' : '$v';

/// [v] as a whole number, also when it came as text.
int? jsonInt(Object? v) {
  if (v is num) return v.toInt();
  if (v is String) return int.tryParse(v);
  return null;
}
