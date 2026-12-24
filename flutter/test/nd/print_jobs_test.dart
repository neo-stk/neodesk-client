// Print jobs of the other computer: one question at a time, with the number
// of jobs behind it (neodesk#1359).

import 'dart:async';

import 'package:flutter_hbb/models/print_jobs.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  late List<int> asked;
  late Completer<bool> answer;
  late PrintJobs jobs;

  setUp(() {
    asked = [];
    jobs = PrintJobs((job) {
      asked.add(job.id);
      answer = Completer();
      return answer.future;
    });
  });

  void come(int from, int to) {
    for (var id = from; id <= to; id++) {
      jobs.add(PrintJob(id: id, path: 'job/$id'));
    }
  }

  test('asks about one job at a time and counts the ones behind it', () async {
    come(1, 3);
    expect(asked, [1]);
    expect(jobs.waiting.value, 2);
    answer.complete(true);
    await pumpEventQueue();
    expect(asked, [1, 2]);
    expect(jobs.waiting.value, 1);
    come(4, 4);
    expect(asked, [1, 2]);
    expect(jobs.waiting.value, 2);
  });

  test('refusing all ends the questions, a later job asks again', () async {
    come(1, 50);
    jobs.refuseAll();
    expect(jobs.waiting.value, 0);
    answer.complete(true);
    await pumpEventQueue();
    expect(asked, [1]);
    come(51, 51);
    expect(asked, [1, 51]);
    expect(jobs.waiting.value, 0);
  });

  test('a dialog that went away without an answer takes the others with it',
      () async {
    come(1, 3);
    answer.complete(false);
    await pumpEventQueue();
    expect(asked, [1]);
    expect(jobs.waiting.value, 0);
  });

  test('takes the first ones when the rest prints without asking', () async {
    come(1, 15);
    expect(jobs.take(10).map((job) => job.id), [for (var i = 2; i <= 11; i++) i]);
    expect(jobs.waiting.value, 4);
    answer.complete(true);
    await pumpEventQueue();
    expect(asked, [1, 12]);
  });
}
