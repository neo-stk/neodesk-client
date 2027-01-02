import 'package:file_picker/file_picker.dart';

/// A file on this computer the person adds to a message or a ticket.
class NdLocalFile {
  const NdLocalFile(this.path, this.size);
  final String path;
  final int size;

  String get name => ndFileName(path);
}

/// The name of the file at [path], with either separator.
String ndFileName(String path) => path.split(RegExp(r'[\\/]')).last;

/// Lets the person choose files; none when they cancel.
Future<List<NdLocalFile>> ndPickFiles() async {
  final result = await FilePicker.platform.pickFiles(allowMultiple: true);
  return [
    for (final f in result?.files ?? const <PlatformFile>[])
      if (f.path != null) NdLocalFile(f.path!, f.size)
  ];
}
