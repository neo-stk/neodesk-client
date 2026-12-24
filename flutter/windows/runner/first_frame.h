#ifndef NEODESK_RUNNER_FIRST_FRAME_H_
#define NEODESK_RUNNER_FIRST_FRAME_H_

#include <windows.h>

#include <map>

// Sees to it that a window shows its content once it is visible.
//
// A frame drawn for a size the window no longer has is dropped, and nothing
// asks for another one: the window then stays empty until its size changes
// (see kForceRedrawTimerId in flutter_window.cpp). The plugin for the session
// windows changes the size of the drawing area once after it showed the
// window. On a slow start that is too early (neo-stk/neodesk#1367). The timer
// in flutter_window.cpp ends with the first frame, which the connection
// window draws while it is still hidden, before it gets its size
// (neo-stk/neodesk#1169).
//
// Flutter's window waits up to 100 ms in a change of its size, until a frame
// of the new size is on the screen. So a change that returns sooner says that
// the content is there.
namespace first_frame {

constexpr UINT kIntervalMs = 500;
constexpr ULONGLONG kGiveUpAfterMs = 30000;
// Below Flutter's 100 ms, with room for the clock's steps of 16 ms
constexpr ULONGLONG kShownWithinMs = 75;

struct Window {
  HWND view;
  // 0 while the window is hidden or minimized
  ULONGLONG visible_since;
};

// By timer. Only the window thread uses it.
inline std::map<UINT_PTR, Window>& Windows() {
  static std::map<UINT_PTR, Window> windows;
  return windows;
}

// Makes the drawing area one pixel wider and gives it its size back. True when
// a frame of that size was shown.
inline bool ShowFrame(HWND view) {
  RECT rect{};
  GetWindowRect(view, &rect);
  const int width = rect.right - rect.left;
  const int height = rect.bottom - rect.top;
  constexpr UINT kFlags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOOWNERZORDER |
                          SWP_NOACTIVATE | SWP_FRAMECHANGED;
  SetWindowPos(view, nullptr, 0, 0, width + 1, height, kFlags);
  const ULONGLONG start = GetTickCount64();
  SetWindowPos(view, nullptr, 0, 0, width, height, kFlags);
  return GetTickCount64() - start < kShownWithinMs;
}

inline void CALLBACK OnTimer(HWND, UINT, UINT_PTR timer, DWORD) {
  const auto entry = Windows().find(timer);
  if (entry == Windows().end()) {
    KillTimer(nullptr, timer);
    return;
  }
  Window& window = entry->second;
  const auto stop = [&] {
    KillTimer(nullptr, timer);
    Windows().erase(timer);
  };
  if (!IsWindow(window.view)) {
    stop();
    return;
  }
  const HWND top = GetAncestor(window.view, GA_ROOT);
  if (!IsWindowVisible(top) || IsIconic(top)) {
    window.visible_since = 0;
    return;
  }
  const ULONGLONG now = GetTickCount64();
  if (window.visible_since == 0) {
    // Its place and size are still being set
    window.visible_since = now;
    return;
  }
  const HWND view = window.view;
  const bool late = now - window.visible_since > kGiveUpAfterMs;
  // It can run other messages, so `window` isn't used after it
  if (ShowFrame(view) || late) {
    stop();
  }
}

// `view` is Flutter's own window inside the one to watch. A view that is
// watched already stays with its timer.
inline void Watch(HWND view) {
  for (const auto& entry : Windows()) {
    if (entry.second.view == view) {
      return;
    }
  }
  if (const UINT_PTR timer = SetTimer(nullptr, 0, kIntervalMs, OnTimer)) {
    Windows()[timer] = Window{view, 0};
  }
}

}  // namespace first_frame

#endif  // NEODESK_RUNNER_FIRST_FRAME_H_
