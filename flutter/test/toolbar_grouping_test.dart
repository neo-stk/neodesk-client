import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/toolbar.dart';
import 'package:flutter_hbb/desktop/widgets/remote_toolbar.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

void main() {
  test(
      'Block user input goes under Their computer, though its text changes with its state',
      () {
    final other = TTextMenu(child: const SizedBox(), onPressed: () {});
    final blockInput = TTextMenu(
        label: 'Block user input',
        child: Obx(() => const Text('Block user input')),
        onPressed: () {});
    final found = findToolbarControl(
        [other, blockInput], const ['Restart remote device', 'Block user input']);
    expect(found, same(blockInput));
  });
}
