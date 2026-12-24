import 'dart:collection';

import 'package:flutter/foundation.dart';
import 'package:get/get.dart';

/// A print job of the other computer that needs an answer here
class PrintJob {
  const PrintJob(
      {required this.id,
      required this.path,
      this.tooMany = false,
      this.most = 0});

  final int id;
  final String path;

  /// It asks although jobs print right away, because more than [most] came
  /// within a minute (src/client/print_pace.rs).
  final bool tooMany;
  final int most;
}

/// The print jobs of a session, asked about one after the other
class PrintJobs {
  PrintJobs(this._ask);

  /// Asks about a job. False when the dialog went away without an answer,
  /// as when the connection ends: the other jobs go with it.
  final Future<bool> Function(PrintJob job) _ask;
  final _jobs = Queue<PrintJob>();
  bool _asking = false;

  /// How many wait behind the one that is asked about
  final RxInt waiting = 0.obs;

  Future<void> add(PrintJob job) async {
    _jobs.add(job);
    if (_asking) {
      waiting.value = _jobs.length;
      return;
    }
    _asking = true;
    try {
      while (_jobs.isNotEmpty) {
        final next = _jobs.removeFirst();
        waiting.value = _jobs.length;
        if (!await _ask(next)) refuseAll();
      }
    } catch (e) {
      debugPrint('Failed to ask about a print job: $e');
      refuseAll();
    } finally {
      _asking = false;
    }
  }

  /// Takes up to [most] waiting jobs, the first ones first
  List<PrintJob> take(int most) {
    final taken = <PrintJob>[];
    while (_jobs.isNotEmpty && taken.length < most) {
      taken.add(_jobs.removeFirst());
    }
    waiting.value = _jobs.length;
    return taken;
  }

  void refuseAll() {
    _jobs.clear();
    waiting.value = 0;
  }
}
