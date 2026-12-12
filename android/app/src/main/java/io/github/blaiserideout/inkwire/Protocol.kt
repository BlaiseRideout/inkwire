package io.github.blaiserideout.inkwire

/** Constants mirrored from protocol/inkwire_proto.h (PROTOCOL.md v0.1). */
object Proto {
    const val DEFAULT_PORT = 47820
    /** PREFERENCES flags bit (host to device): the panel may follow SET_REFRESH down if seamless. */
    const val PREF_PANEL_FOLLOWS = 1
    const val AOA_MANUFACTURER = "Inkwire"
    const val AOA_MODEL = "InkwireDesktop"
    const val MDNS_SERVICE = "_inkwire._tcp"
    const val MDNS_HOST_SERVICE = "_inkwire-host._tcp"
    const val VERSION = "0.1"

    const val MSG_TOUCH = 0x0020
    const val MSG_PEN = 0x0021
    const val MSG_KEY = 0x0022
    const val MSG_DEVICE_EVENT = 0x0023
    const val MSG_MOUSE = 0x0024

    const val INPUT_TOUCH = 1 shl 0
    const val INPUT_PEN = 1 shl 1
    const val INPUT_PEN_PRESSURE = 1 shl 2
    const val INPUT_PEN_TILT = 1 shl 3
    const val INPUT_PEN_HOVER = 1 shl 4
    const val INPUT_PEN_ERASER = 1 shl 5
    const val INPUT_PEN_BUTTONS = 1 shl 6
    const val INPUT_KEYBOARD = 1 shl 7
    const val INPUT_MOUSE = 1 shl 8

    const val MOUSE_LEFT = 1 shl 0
    const val MOUSE_RIGHT = 1 shl 1
    const val MOUSE_MIDDLE = 1 shl 2
    const val MOUSE_BACK = 1 shl 3
    const val MOUSE_FORWARD = 1 shl 4

    const val PEN_TOOL_NONE = 0
    const val PEN_TOOL_PEN = 1
    const val PEN_TOOL_ERASER = 2
    const val PEN_IN_RANGE = 1 shl 0
    const val PEN_TOUCHING = 1 shl 1
    const val PEN_BUTTON1 = 1 shl 2
    const val PEN_BUTTON2 = 1 shl 3
    const val PEN_BUTTON3 = 1 shl 4

    const val TOUCH_LIFTED = 0
    const val TOUCH_DOWN = 1
    const val TOUCH_CANCELLED = 2

    // Session end kinds reported by the native side (match EndKind in session.h).
    const val END_LOST = 0
    const val END_ENDED = 1
    const val END_HOST_SUSPEND = 4
    const val END_REPLACED = 5
    const val RECONNECT_GRACE_MS = 30_000L

    const val DEV_BACKGROUND = 1
    const val DEV_FOREGROUND = 2
}
