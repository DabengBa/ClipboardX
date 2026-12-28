// Test-only, non-activating surface. The Rust host sends a synthetic state and
// a count. Never open the production clipboard, register hotkeys or save frames
// during a run.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <fcntl.h>
#include <io.h>
#include <windows.h>
#endif
static uint32_t glyph[2][128 * 128], px[76 * 116];
static int w, h;
static unsigned blend(unsigned a, unsigned b, int t) {
  unsigned v = 0;
  for (int i = 0; i < 24; i += 8)
    v |= ((((a >> i) & 255) * (255 - t) + ((b >> i) & 255) * t + 127) / 255)
         << i;
  return v | 0xff000000u;
}
static void raster(int scale, int dark, int active) {
  w = 38 * scale / 2;
  h = 58 * scale / 2;
  for (int j = 0; j < h; j++)
    for (int i = 0; i < w; i++) {
      int x = (i * 2 + 1) * 128 / scale, y = (j * 2 + 1) * 128 / scale;
      int a = x - 19 * 128, b = y < 19 * 128   ? y - 19 * 128
                                : y > 39 * 128 ? y - 39 * 128
                                               : 0;
      int r = a * a + b * b;
      unsigned c = blend(dark ? 0x39475e : 0xffffff, dark ? 0x141e32 : 0xdcecff,
                         j * 255 / h);
      if (r > 18 * 18 * 128 * 128)
        c = dark ? 0xff7290ad : 0xff93b4dc;
      if (r > 19 * 19 * 128 * 128)
        c = 0;
      int u = x - 7 * 128, v = y - 17 * 128;
      if (u >= 0 && v >= 0 && u < 24 * 128 && v < 24 * 128) {
        unsigned p = glyph[dark][v / 24 * 128 + u / 24];
        c = blend(c, p, p >> 24);
      }
      int q = y - 47 * 128;
      if (active && a * a + q * q < 9 * 128 * 128)
        c = 0xff009d75;
      px[j * w + i] = c;
    }
}
static void assets(void) {
  FILE *f;
  for (int i = 0; i < 2; i++) {
    f = fopen(i ? "night.bgra" : "light.bgra", "rb");
    if (!f || fread(glyph[i], sizeof glyph[i], 1, f) != 1)
      exit(3);
    fclose(f);
  }
  raster(2, 0, 0);
}
static int export_frames(void) {
#ifdef _WIN32
  if (_setmode(_fileno(stdout), _O_BINARY) == -1)
    return 4;
#endif
  FILE *f = stdout;
  for (int s = 2; s <= 4; s++)
    for (int d = 0; d < 2; d++)
      for (int a = 0; a < 2; a++) {
        raster(s, d, a);
        if (fwrite(px, 4, w * h, f) != (size_t)(w * h))
          exit(5);
      }
  return fflush(f) ? 5 : 0;
}
#ifdef _WIN32
static HWND wnd;
static int paints;
static LRESULT CALLBACK proc(HWND hwnd, UINT m, WPARAM a, LPARAM b) {
  if (m == WM_PAINT) {
    PAINTSTRUCT ps;
    HDC dc = BeginPaint(hwnd, &ps);
    BITMAPINFO bi = {0};
    bi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    bi.bmiHeader.biWidth = w;
    bi.bmiHeader.biHeight = -h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    if (!SetDIBitsToDevice(dc, 0, 0, w, h, 0, 0, 0, h, px, &bi, DIB_RGB_COLORS))
      exit(7);
    EndPaint(hwnd, &ps);
    GdiFlush();
    paints++;
    return 0;
  }
  return DefWindowProcW(hwnd, m, a, b);
}
static void private_desktop(void) {
  wchar_t desk[80];
  swprintf_s(desk, 80, L"ClipboardXCost%lu", GetCurrentProcessId());
  HDESK hd = CreateDesktopW(
      desk, 0, 0, 0,
      DESKTOP_CREATEWINDOW | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS, 0);
  if (!hd || !SetThreadDesktop(hd))
    exit(34);
}
static void start(void) {
  private_desktop();
  SetProcessDPIAware();
  WNDCLASSW c = {0};
  c.lpfnWndProc = proc;
  c.hInstance = GetModuleHandleW(0);
  c.lpszClassName = L"CbxBenchCapsule";
  if (!RegisterClassW(&c))
    exit(8);
  wnd = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, c.lpszClassName,
                        L"", WS_POPUP, 32, 32, w, h, 0, 0, c.hInstance, 0);
  if (!wnd ||
      !SetWindowRgn(wnd, CreateRoundRectRgn(0, 0, w + 1, h + 1, w, w), 0))
    exit(9);
  ShowWindow(wnd, SW_SHOWNOACTIVATE);
}
static void paint(void) {
  int p = paints;
  if (!RedrawWindow(wnd, 0, 0, RDW_INVALIDATE | RDW_UPDATENOW) || paints <= p)
    exit(10);
}
#elif defined(__APPLE__)
#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
static NSPanel *panel;
static int paints;
@interface Chip : NSView
@end
@implementation Chip
- (void)drawRect:(NSRect)dirty {
  CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
  CGDataProviderRef data = CGDataProviderCreateWithData(0, px, w * h * 4, 0);
  CGImageRef im = CGImageCreate(w, h, 8, 32, w * 4, cs,
                                kCGBitmapByteOrder32Little |
                                    kCGImageAlphaPremultipliedFirst,
                                data, 0, false, kCGRenderingIntentDefault);
  if (!im)
    exit(6);
  CGContextDrawImage(NSGraphicsContext.currentContext.CGContext, self.bounds,
                     im);
  CGImageRelease(im);
  CGDataProviderRelease(data);
  CGColorSpaceRelease(cs);
  paints++;
}
@end
static void start(void) {
  [NSApplication sharedApplication];
  [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
#ifndef CBX_EMBED
  [NSApp finishLaunching];
#endif
  panel =
      [[NSPanel alloc] initWithContentRect:NSMakeRect(32, 32, w, h)
                                 styleMask:NSWindowStyleMaskBorderless |
                                           NSWindowStyleMaskNonactivatingPanel
                                   backing:NSBackingStoreBuffered
                                     defer:NO];
  panel.opaque = NO;
  panel.backgroundColor = NSColor.clearColor;
  panel.hasShadow = NO;
  panel.ignoresMouseEvents = YES;
  panel.contentView = [[Chip alloc] initWithFrame:NSMakeRect(0, 0, w, h)];
  [panel orderFrontRegardless];
}
static void paint(void) {
  @autoreleasepool {
    int p = paints;
    [panel.contentView setNeedsDisplay:YES];
    [panel display];
    [CATransaction flush];
    if (paints <= p)
      exit(10);
  }
}
#else
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/shape.h>
static Display *d;
static Window win;
static XImage *im;
static void start(void) {
  d = XOpenDisplay(0);
  if (!d)
    exit(8);
  win = XCreateSimpleWindow(d, DefaultRootWindow(d), 32, 32, w, h, 0, 0, 0);
  XRectangle lines[58];
  for (int j = 0; j < h; j++) {
    int left = 0;
    while (left < w && !px[j * w + left])
      left++;
    if (left >= w / 2)
      exit(13);
    lines[j] = (XRectangle){left, j, w - 2 * left, 1};
  }
  XShapeCombineRectangles(d, win, ShapeBounding, 0, 0, lines, h, ShapeSet,
                          YXBanded);
  im = XCreateImage(d, DefaultVisual(d, 0), 24, ZPixmap, 0, (char *)px, w, h,
                    32, w * 4);
  if (!im || im->bits_per_pixel != 32)
    exit(9);
  XSelectInput(d, win, ExposureMask);
  XMapWindow(d, win);
  XSync(d, False);
}
static void paint(void) {
  XPutImage(d, win, DefaultGC(d, 0), im, 0, 0, 0, 0, w, h);
  XSync(d, False);
}
#endif
#ifndef CBX_EMBED
static int run(void) {
  start();
  int count = 0;
  char key;
  while (scanf(" %c %d", &key, &count) == 2) {
    if ((key != 'l' && key != 'd' && key != 'x') || count < 0)
      return 12;
    raster(2, key == 'd', key == 'x');
    paint();
    printf("%c %d\n", key, count);
    fflush(stdout);
  }
  return 0;
}
int main(int argc, char **argv) {
  if (argc != 2)
    return 11;
  assets();
  if (!strcmp(argv[1], "--frames"))
    return export_frames();
  if (strcmp(argv[1], "--probe"))
    return 11;
#ifdef __APPLE__
  @autoreleasepool {
    return run();
  }
#else
  return run();
#endif
}
#else
// Linked into a diagnostic driver. Only notify is called from worker threads.
#ifdef _WIN32
static DWORD owner;
#elif !defined(__APPLE__)
#include <errno.h>
#include <poll.h>
#include <sys/eventfd.h>
#include <unistd.h>
static int doorbell;
#endif

void capsule_init(int visible) {
#ifdef __APPLE__
  @autoreleasepool {
    [NSApplication sharedApplication];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
    [NSApp finishLaunching];
  }
#elif !defined(_WIN32)
  doorbell = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
  if (doorbell < 0)
    exit(15);
#endif
  if (visible) {
    assets();
    start();
  }
#ifdef _WIN32
  if (!visible)
    private_desktop();
  MSG msg;
  owner = GetCurrentThreadId();
  PeekMessageW(&msg, NULL, 0, 0, PM_NOREMOVE);
#endif
}

void capsule_notify(void) {
#ifdef _WIN32
  if (!PostThreadMessageW(owner, WM_APP + 1, 0, 0))
    exit(16);
#elif defined(__APPLE__)
  @autoreleasepool {
    NSEvent *ev = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                     location:NSZeroPoint modifierFlags:0
                                    timestamp:0 windowNumber:0 context:nil
                                      subtype:123 data1:0 data2:0];
    [NSApp postEvent:ev atStart:NO];
  }
#else
  eventfd_t one = 1;
  while (eventfd_write(doorbell, one) != 0) {
    if (errno == EAGAIN)
      break;
    if (errno != EINTR)
      exit(16);
  }
#endif
}

void capsule_wait(void) {
  for (;;) {
#ifdef _WIN32
    MSG msg;
    if (GetMessageW(&msg, NULL, 0, 0) <= 0)
      exit(17);
    if (!msg.hwnd && msg.message == WM_APP + 1)
      return;
    TranslateMessage(&msg);
    DispatchMessageW(&msg);
#elif defined(__APPLE__)
    @autoreleasepool {
      NSEvent *ev = [NSApp nextEventMatchingMask:NSEventMaskAny
                                       untilDate:NSDate.distantFuture
                                          inMode:NSDefaultRunLoopMode dequeue:YES];
      if (ev.type == NSEventTypeApplicationDefined && ev.subtype == 123)
        return;
      if (ev)
        [NSApp sendEvent:ev];
      [NSApp updateWindows];
    }
#else
    while (d && XPending(d)) {
      XEvent ev;
      XNextEvent(d, &ev);
      if (ev.type == Expose && !ev.xexpose.count)
        paint();
    }
    struct pollfd fds[2] = {{doorbell, POLLIN, 0},
                            {d ? ConnectionNumber(d) : -1, POLLIN, 0}};
    if (poll(fds, 2, -1) < 0) {
      if (errno == EINTR)
        continue;
      exit(17);
    }
    if ((fds[0].revents | fds[1].revents) & (POLLERR | POLLHUP | POLLNVAL))
      exit(17);
    if (fds[0].revents & POLLIN) {
      eventfd_t value;
      if (eventfd_read(doorbell, &value) == 0)
        return;
      if (errno != EINTR && errno != EAGAIN)
        exit(17);
    }
#endif
  }
}

void capsule_draw(int key) {
  raster(2, key == 'd', key == 'x');
  paint();
}
#endif
