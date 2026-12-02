"""Run in an isolated SSH PTY. Probe the first row with window_latency.c."""

import os
import termios
import tty


def main():
    saved = termios.tcgetattr(0)
    light = False
    try:
        tty.setraw(0)
        os.write(1, b"\x1b[?1049h\x1b[2J\x1b[H\x1b[?25l")
        while data := os.read(0, 256):
            if b"\x03" in data or b"\x04" in data:
                break
            for key in data:
                if key == ord(" "):
                    light = not light
                    color = b"\x1b[47m" if light else b"\x1b[40m"
                    os.write(1, b"\x1b[H" + color + b" " * 32 + b"\x1b[0m")
    finally:
        os.write(1, b"\x1b[?25h\x1b[?1049l")
        termios.tcsetattr(0, termios.TCSANOW, saved)


if __name__ == "__main__":
    main()
