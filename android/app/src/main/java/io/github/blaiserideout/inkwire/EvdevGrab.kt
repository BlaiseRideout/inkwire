package io.github.blaiserideout.inkwire

/** EVIOCGRAB for the Shizuku shell service (native helper in cpp/evdev_grab.cpp). */
object EvdevGrab {
    /** Loads the helper: "" on success, else what went wrong. */
    fun load(): String = try {
        System.loadLibrary("inkwire_evdev")
        ""
    } catch (e: Throwable) {
        "can't load the keyboard grab helper: ${e.message}"
    }

    /** Grabs the evdev node open as [fd]: 0, or the errno. Closing the fd lets it go. */
    @JvmStatic external fun grab(fd: Int): Int
}
