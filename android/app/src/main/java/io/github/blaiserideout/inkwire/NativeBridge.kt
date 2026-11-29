package io.github.blaiserideout.inkwire

import java.nio.ByteBuffer

/** Thin wrapper over the native client (libinkwire.so). One instance per Activity. */
class NativeBridge(
    info: DeviceProbe.Info,
    wifiAssist: Boolean,
    private val onConfigureCb: (width: Int, height: Int, refreshMhz: Int) -> Unit,
    private val onStatusCb: (String) -> Unit,
) {
    private var handle: Long = nativeCreate(
        info.panelWidth, info.panelHeight, info.physicalWidthUm, info.physicalHeightUm,
        info.refreshMhz, info.inputCaps, info.maxTouchPoints, info.penMaxTiltDeg,
        info.name, info.appVersion, wifiAssist,
    )

    val ok: Boolean get() = handle != 0L
    val hasPyroWave: Boolean get() = handle != 0L && nativeHasPyroWave(handle)

    fun setSurface(surface: android.view.Surface?) { if (ok) nativeSetSurface(handle, surface) }
    /** Blocks until the session on [fd] ends. Call from a background thread. */
    fun runSession(fd: Int) { if (ok) nativeRunSession(handle, fd) }
    fun stopSession() { if (ok) nativeStopSession(handle) }
    fun send(type: Int, buf: ByteBuffer, len: Int): Boolean = ok && nativeSend(handle, type, buf, len)
    fun setLowLatency(on: Boolean) { if (ok) nativeSetLowLatency(handle, on) }

    fun destroy() {
        if (ok) nativeDestroy(handle)
        handle = 0
    }

    // Called from native threads.
    @Suppress("unused")
    private fun onConfigure(width: Int, height: Int, refreshMhz: Int) = onConfigureCb(width, height, refreshMhz)
    @Suppress("unused")
    private fun onStatus(status: String) = onStatusCb(status)

    private external fun nativeCreate(
        panelW: Int, panelH: Int, physWUm: Int, physHUm: Int, refreshMhz: IntArray, inputCaps: Int,
        maxTouch: Int, penTiltDeg: Int, name: String, version: String, wifiAssist: Boolean,
    ): Long
    private external fun nativeDestroy(handle: Long)
    private external fun nativeHasPyroWave(handle: Long): Boolean
    private external fun nativeSetSurface(handle: Long, surface: android.view.Surface?)
    private external fun nativeRunSession(handle: Long, fd: Int)
    private external fun nativeStopSession(handle: Long)
    private external fun nativeSend(handle: Long, type: Int, buf: ByteBuffer, len: Int): Boolean
    private external fun nativeSetLowLatency(handle: Long, on: Boolean)

    companion object {
        init { System.loadLibrary("inkwire") }
    }
}
