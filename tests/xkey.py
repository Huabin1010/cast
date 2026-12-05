#!/usr/bin/env python3
"""给 X11 窗口发一个按键(XSendEvent),用来测试 Esc / F11。用法: xkey.py <窗口id> <键名,如 Escape>"""
import ctypes
import sys

x = ctypes.CDLL("libX11.so.6")
x.XOpenDisplay.restype = ctypes.c_void_p
x.XOpenDisplay.argtypes = [ctypes.c_char_p]
x.XDefaultRootWindow.restype = ctypes.c_ulong
x.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x.XStringToKeysym.restype = ctypes.c_ulong
x.XStringToKeysym.argtypes = [ctypes.c_char_p]
x.XKeysymToKeycode.restype = ctypes.c_ubyte
x.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
x.XSendEvent.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_long, ctypes.c_void_p]
x.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
x.XCloseDisplay.argtypes = [ctypes.c_void_p]


class XKeyEvent(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("serial", ctypes.c_ulong), ("send_event", ctypes.c_int),
                ("display", ctypes.c_void_p), ("window", ctypes.c_ulong), ("root", ctypes.c_ulong),
                ("subwindow", ctypes.c_ulong), ("time", ctypes.c_ulong), ("x", ctypes.c_int),
                ("y", ctypes.c_int), ("x_root", ctypes.c_int), ("y_root", ctypes.c_int),
                ("state", ctypes.c_uint), ("keycode", ctypes.c_uint), ("same_screen", ctypes.c_int)]


class XEvent(ctypes.Union):
    _fields_ = [("xkey", XKeyEvent), ("pad", ctypes.c_long * 24)]


def main():
    win = int(sys.argv[1], 0)
    d = x.XOpenDisplay(None)
    if not d:
        sys.exit("no X display")
    ev = XEvent()
    k = ev.xkey
    k.display, k.window, k.root, k.same_screen = d, win, x.XDefaultRootWindow(d), 1
    k.keycode = x.XKeysymToKeycode(d, x.XStringToKeysym(sys.argv[2].encode()))
    for t, mask in ((2, 1), (3, 2)):  # KeyPress / KeyRelease
        k.type = t
        x.XSendEvent(d, win, 1, mask, ctypes.byref(ev))
    x.XSync(d, 0)
    x.XCloseDisplay(d)


main()
