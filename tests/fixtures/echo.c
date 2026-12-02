/* Deterministic X11 remote screen for the opt-in RDP input and paint tests. */
#include <X11/Xlib.h>
#include <X11/keysym.h>

int main(void) {
    Display* d = XOpenDisplay(NULL);
    if (!d) return 1;
    int s = DefaultScreen(d);
    Window w = XCreateSimpleWindow(d, RootWindow(d,s), 0,0,480,320,0,0,0);
    XSelectInput(d,w,ExposureMask | KeyPressMask | ButtonPressMask | ButtonReleaseMask |
                     PointerMotionMask | StructureNotifyMask);
    XMapRaised(d,w);
    GC gc = XCreateGC(d,w,0,0);
    int on = 0, keys = 0, drag = 0, wheel = 0;
    for (;;) {
        XEvent e;
        XNextEvent(d,&e);
        if (e.type == MapNotify || e.type == ButtonPress)
            XSetInputFocus(d,w,RevertToParent,CurrentTime);
        if (e.type == KeyPress && XLookupKeysym(&e.xkey,0) == XK_space) on = !on;
        if (e.type == KeyPress && XLookupKeysym(&e.xkey,0) == XK_a) keys = (keys+1) & 255;
        if (e.type == ButtonPress && e.xbutton.button == Button1) drag = 0;
        if (e.type == MotionNotify && (e.xmotion.state & Button1Mask)) drag = 101;
        if (e.type == ButtonRelease && e.xbutton.button == Button1 && drag == 101) drag = 202;
        if (e.type == ButtonPress && e.xbutton.button == Button4) wheel = (wheel+1) & 255;
        XSetForeground(d,gc,on ? WhitePixel(d,s) : BlackPixel(d,s));
        XFillRectangle(d,w,gc,0,0,480,320);
        XSetForeground(d,gc,0x24ab31);
        XFillRectangle(d,w,gc,0,0,8,8);
        int value[] = { keys, drag, wheel };
        for (int i = 0; i < 3; ++i) {
            /* Binary cells survive lossy codecs without rounding adjacent counter values together. */
            for (int bit = 0; bit < 8; ++bit) {
                XSetForeground(d,gc,(value[i] & (1 << bit)) ? WhitePixel(d,s) : BlackPixel(d,s));
                XFillRectangle(d,w,gc,80+(i*8+bit)*12,0,12,12);
            }
        }
        XFlush(d);
    }
}
