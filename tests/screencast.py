"""Check video frames from the public ScreenCast portal inside the login VM."""

import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

import dbus
import gi
from dbus.mainloop.glib import DBusGMainLoop

gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk

DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
destination = "org.freedesktop.portal.Desktop"
root = "/org/freedesktop/portal/desktop"
portal = dbus.Interface(
    bus.get_object(destination, root), "org.freedesktop.portal.ScreenCast"
)


def request(method, *args, **options):
    token = f"probe_{method}"
    sender = bus.get_unique_name()[1:].replace(".", "_")
    path = f"{root}/request/{sender}/{token}"
    loop = GLib.MainLoop()
    response = []

    def receive(status, results):
        response.append((status, results))
        loop.quit()

    match = bus.add_signal_receiver(
        receive, "Response", "org.freedesktop.portal.Request", destination, path
    )
    try:
        handle = getattr(portal, method)(*args, dict(options, handle_token=token))
        assert handle == path, handle
        timer = GLib.timeout_add_seconds(10, loop.quit)
        loop.run()
        if not response:
            raise TimeoutError(method)
        GLib.source_remove(timer)
        status, results = response[0]
        if method == "SelectSources" and sys.argv[4] == "cancel":
            assert status == 1 and "streams" not in results, (method, status)
            return None
        assert status == 0, (method, status)
        return results
    finally:
        match.remove()


def capture(session):
    selected = request(
        "SelectSources", session, types=dbus.UInt32(1), cursor_mode=dbus.UInt32(1)
    )
    if selected is None:
        # The portal closes the session when source selection is cancelled.
        print("SCREENCAST_CANCELLED")
        return
    ((node, properties),) = request("Start", session, "")["streams"]
    width, height = map(int, sys.argv[1:3])
    assert tuple(properties["size"]) == (width, height), properties
    reader = "gst-stream" if sys.argv[4] == "gstreamer" else "read-stream"
    fd = portal.OpenPipeWireRemote(session, {}).take()
    try:
        with ThreadPoolExecutor(max_workers=1) as pool:
            result = pool.submit(
                subprocess.check_output,
                [reader, str(fd), str(node), str(width), str(height)],
                pass_fds=(fd,),
                timeout=12,
            )
            while not result.done():
                area.queue_draw()
                GLib.timeout_add(100, loop.quit)
                loop.run()
            frame = result.result()
    finally:
        os.close(fd)
    frames = [line.split() for line in frame.decode().splitlines()]
    # Ignore one startup frame. Require continuous delivery and motion.
    samples = frames[1:]
    assert len(samples) >= 30, len(samples)
    start = previous = changed = int(samples[0][0])
    marker = None
    max_gap = 0
    for timestamp, top, middle, bottom, pixel in samples:
        now = int(timestamp)
        assert 0 <= now - previous <= 1000, ("delivery gap", now - previous)
        assert now - changed <= 1000, ("stale marker", now - changed)
        max_gap = max(max_gap, now - previous)
        previous = now
        assert [top, middle, bottom] == [color.hex()] * 3, (top, middle, bottom)
        assert pixel.startswith("ff00"), pixel
        if marker != pixel:
            marker = pixel
            changed = now
    assert previous - start >= 6000, previous - start
    print(f"SCREENCAST_OK {reader} {width}x{height} frames={len(samples)} "
          f"duration_ms={previous - start} max_gap_ms={max_gap}")


# A regular window sits above the shell wallpaper on both logins.
window = Gtk.Window()
window.set_default_size(960, 640)
color = bytes.fromhex(sys.argv[3])


def paint(widget, context):
    context.set_source_rgb(*(channel / 255 for channel in color))
    context.paint()
    context.set_source_rgb(1, 0, GLib.get_monotonic_time() % 1000000 / 1000000)
    width, height = widget.get_allocated_width(), widget.get_allocated_height()
    context.rectangle(width * 0.2, height * 0.25, width * 0.22, height * 0.5)
    context.fill()


area = Gtk.DrawingArea()
area.connect("draw", paint)
window.add(area)
window.show_all()
loop = GLib.MainLoop()
clock = window.get_frame_clock()
handler = clock.connect("after-paint", lambda clock: loop.quit())
loop.run()
clock.disconnect(handler)
window.get_display().sync()
window.get_display().flush()
session = dbus.ObjectPath(
    request("CreateSession", session_handle_token="probe")["session_handle"]
)
try:
    capture(session)
finally:
    if sys.argv[4] != "cancel":
        bus.get_object(destination, session).Close(
            dbus_interface="org.freedesktop.portal.Session"
        )
    window.destroy()
