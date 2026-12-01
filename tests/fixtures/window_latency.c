/* Run on the isolated client display with x,y inside echo.c's changing square. */
#define _DEFAULT_SOURCE
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/keysym.h>
#include <X11/extensions/XTest.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

static double milliseconds(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return 1000.0 * t.tv_sec + t.tv_nsec / 1000000.0;
}

static unsigned long pixel(Display* display, int x, int y) {
    XImage* image = XGetImage(display, DefaultRootWindow(display), x, y, 1, 1, AllPlanes, ZPixmap);
    if (!image) { fprintf(stderr, "XGetImage failed\n"); exit(1); }
    unsigned long color = XGetPixel(image, 0, 0);
    XDestroyImage(image);
    return color;
}

static int compare(const void* a, const void* b) {
    double x = *(const double*)a, y = *(const double*)b;
    return (x > y) - (x < y);
}

int main(int argc, char** argv) {
    if (argc != 3) { fprintf(stderr, "Usage: %s x y\n", argv[0]); return 2; }
    Display* display = XOpenDisplay(NULL);
    if (!display) return 1;
    int x = atoi(argv[1]), y = atoi(argv[2]);
    KeyCode key = XKeysymToKeycode(display, XK_space);
    XTestFakeMotionEvent(display, -1, x + 15, y + 15, 0);
    XTestFakeButtonEvent(display, 1, True, 0);
    XTestFakeButtonEvent(display, 1, False, 0);
    XSync(display, False);
    usleep(200000);

    double samples[64];
    for (int i = 0; i < 66; ++i) {
        unsigned long before = pixel(display, x, y);
        double start = milliseconds();
        XTestFakeKeyEvent(display, key, True, 0);
        XTestFakeKeyEvent(display, key, False, 0);
        XFlush(display);
        while (pixel(display, x, y) == before) {
            if (milliseconds() - start > 2000) {
                fprintf(stderr, "No visual response at (%d,%d)\n", x, y);
                return 1;
            }
            usleep(500);
        }
        if (i >= 2) samples[i - 2] = milliseconds() - start;
    }
    qsort(samples, 64, sizeof(double), compare);
    printf("64 input-to-window samples: p50 %.2f ms, p95 %.2f ms\n", samples[31], samples[60]);
    XCloseDisplay(display);
    return 0;
}
